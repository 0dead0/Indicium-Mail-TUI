//! Application state machine.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;
use imt_core::{Account, AccountId, Address, Draft, Folder, FolderId, Message, MessageBody, NewAccountForm, Tls};
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;
use tui_textarea::TextArea;

use crate::data::{empty_draft, DataSource};
use crate::keymap::{map_key, ComposeField, Focus, KeyAction, Mode, OnboardingField};
use crate::presets::preset_for;
use crate::quote::{build_forward, build_reply};

const SEARCH_PAGE_SIZE: u32 = 500;
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(80);

/// Per-account view state in the sidebar.
#[derive(Debug, Clone)]
pub struct AccountView {
    pub account: Account,
    pub folders: Vec<Folder>,
    pub expanded: bool,
}

/// How the compose modal is currently being dragged with the mouse.
#[derive(Debug, Clone, Copy)]
pub enum ComposeDrag {
    /// Moving the whole window; offsets are cursor-minus-origin at grab time.
    Move { off_x: u16, off_y: u16 },
    /// Resizing from the bottom-right corner.
    Resize,
}

/// Build the body editor textarea with the shared cursor styling.
fn build_body_textarea(text: &str) -> TextArea<'static> {
    let mut body = TextArea::new(text.lines().map(String::from).collect());
    body.set_block(
        ratatui::widgets::Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .border_type(ratatui::widgets::BorderType::Rounded)
            .title("Body"),
    );
    body.set_cursor_line_style(ratatui::style::Style::default());
    body.set_cursor_style(ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::REVERSED));
    body
}

/// State of the compose modal.
pub struct ComposeState {
    pub draft: Draft,
    pub field: ComposeField,
    pub to: Input,
    pub cc: Input,
    pub bcc: Input,
    pub subject: Input,
    pub body: TextArea<'static>,
    pub from_idx: usize,
    /// Explicit modal geometry once moved/resized; None = default centered.
    pub area: Option<ratatui::layout::Rect>,
    /// Active mouse drag, if any.
    pub drag: Option<ComposeDrag>,
    /// Last rendered body inner width, used for hard-wrapping.
    pub wrap_width: u16,
    /// When Some, the "Instruction or Context" dialog is open (Ctrl-T).
    pub instruction: Option<Input>,
}

impl ComposeState {
    fn from_draft(draft: Draft, accounts: &[Account]) -> Self {
        let to = Input::new(addr_join(&draft.to));
        let cc = Input::new(addr_join(&draft.cc));
        let bcc = Input::new(addr_join(&draft.bcc));
        let subject = Input::new(draft.subject.clone());
        let body = build_body_textarea(&draft.body_text);
        let from_idx = accounts.iter().position(|a| a.id == draft.account_id).unwrap_or(0);
        Self {
            draft,
            field: ComposeField::To,
            to,
            cc,
            bcc,
            subject,
            body,
            from_idx,
            area: None,
            drag: None,
            wrap_width: 0,
            instruction: None,
        }
    }

    /// Replace the body text (rebuilds the editor), cursor at the top.
    pub fn set_body_text(&mut self, text: &str) {
        self.body = build_body_textarea(text);
    }

    /// Effective wrap width (falls back to 72 if the body hasn't been laid out).
    fn effective_wrap_width(&self) -> usize {
        let w = self.wrap_width as usize;
        if w >= 8 {
            w
        } else {
            72
        }
    }

    /// Hard-wrap the body to the wrap width, breaking over-long lines at word
    /// boundaries while preserving the user's own line breaks (signatures, etc.).
    /// Used on resize / AI insert / send. Cursor returns to the top.
    pub fn rewrap_body(&mut self) {
        let w = self.effective_wrap_width();
        let text = self.body.lines().join("\n");
        let wrapped = crate::ai::break_long_lines(&text, w);
        if wrapped != text {
            self.set_body_text(&wrapped);
        }
    }

    /// Live wrap while typing: break over-long lines at word boundaries without
    /// reflowing the rest, and keep the cursor where the user is editing.
    pub fn wrap_live(&mut self) {
        let w = self.effective_wrap_width();
        let text = self.body.lines().join("\n");
        let wrapped = crate::ai::break_long_lines(&text, w);
        if wrapped == text {
            return; // nothing exceeded the width
        }
        // Preserve the caret by absolute character offset (break_long_lines only
        // swaps a space for a newline, so total length and indices are stable).
        let (row, col) = self.body.cursor();
        let lines = self.body.lines();
        let mut off = col;
        for r in 0..row {
            off += lines[r].chars().count() + 1;
        }
        let mut body = build_body_textarea(&wrapped);
        // Map the offset back to (row, col) in the wrapped text.
        let mut rem = off;
        let mut target_row = 0usize;
        for (idx, l) in wrapped.split('\n').enumerate() {
            let lc = l.chars().count();
            target_row = idx;
            if rem <= lc {
                break;
            }
            rem -= lc + 1;
        }
        use tui_textarea::CursorMove;
        body.move_cursor(CursorMove::Top);
        body.move_cursor(CursorMove::Head);
        for _ in 0..target_row {
            body.move_cursor(CursorMove::Down);
        }
        body.move_cursor(CursorMove::Head);
        for _ in 0..rem {
            body.move_cursor(CursorMove::Forward);
        }
        self.body = body;
    }

    /// Read inputs back into the underlying draft.
    pub fn sync_to_draft(&mut self, accounts: &[Account]) {
        self.draft.to = parse_addrs(self.to.value());
        self.draft.cc = parse_addrs(self.cc.value());
        self.draft.bcc = parse_addrs(self.bcc.value());
        self.draft.subject = self.subject.value().to_string();
        self.draft.body_text = self.body.lines().join("\n");
        if let Some(acc) = accounts.get(self.from_idx) {
            self.draft.account_id = acc.id;
            self.draft.from = acc.address.clone();
        }
        self.draft.updated_at = chrono::Utc::now();
    }
}

fn addr_join(v: &[Address]) -> String {
    v.iter().map(|a| a.format()).collect::<Vec<_>>().join(", ")
}

fn accept_numeric(key: crossterm::event::KeyEvent) -> bool {
    use crossterm::event::KeyCode;
    match key.code {
        KeyCode::Char(c) => c.is_ascii_digit(),
        KeyCode::Backspace | KeyCode::Delete | KeyCode::Left | KeyCode::Right
        | KeyCode::Home | KeyCode::End => true,
        _ => false,
    }
}

fn parse_addrs(s: &str) -> Vec<Address> {
    s.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if let (Some(lt), Some(gt)) = (s.find('<'), s.rfind('>')) {
                let name = s[..lt].trim().trim_matches('"');
                let email = s[lt + 1..gt].trim();
                if name.is_empty() {
                    Address::new(email)
                } else {
                    Address::named(name, email)
                }
            } else {
                Address::new(s)
            }
        })
        .collect()
}

/// State of the account onboarding modal.
pub struct OnboardingState {
    /// Currently focused field.
    pub field: OnboardingField,
    /// Display name input.
    pub display_name: Input,
    /// Email input.
    pub email: Input,
    /// IMAP host input.
    pub imap_host: Input,
    /// IMAP port input (numeric).
    pub imap_port: Input,
    /// IMAP TLS cycler.
    pub imap_tls: Tls,
    /// SMTP host input.
    pub smtp_host: Input,
    /// SMTP port input (numeric).
    pub smtp_port: Input,
    /// SMTP TLS cycler.
    pub smtp_tls: Tls,
    /// Username input (defaults to email when blank).
    pub username: Input,
    /// Password input (rendered masked). Only for password auth.
    pub password: Input,
    /// Whether OAuth2 is selected (vs password auth).
    pub use_oauth2: bool,
    /// OAuth2 client_id input.
    pub client_id: Input,
    /// OAuth2 client_secret input (optional; leave empty for PKCE-only flows).
    pub client_secret: Input,
    /// Authorization code the user pastes after authorizing in browser.
    pub auth_code: Input,
    /// PKCE verifier generated when the auth URL was first built (stable across re-renders).
    pub oauth_pkce_verifier: Option<String>,
    /// CSRF state token round-tripped through the authorization endpoint.
    pub oauth_state: Option<String>,
    /// Generated auth URL shown to the user.
    pub oauth_auth_url: Option<String>,
    /// Redirect URI used in the auth URL.
    pub oauth_redirect_uri: String,
    /// Tracks which host/port/tls fields have been manually edited so a preset
    /// won't overwrite user input.
    pub user_edited_imap: bool,
    pub user_edited_smtp: bool,
    /// Detected provider name (when a preset was applied).
    pub detected_provider: Option<String>,
    /// Last-applied email domain for preset detection.
    pub last_preset_domain: Option<String>,
    /// Leave a copy of downloaded messages on the server (default true).
    pub keep_on_server: bool,
}

impl OnboardingState {
    /// Build a fresh onboarding state from form defaults.
    pub fn new() -> Self {
        let defaults = NewAccountForm::defaults();
        Self {
            field: OnboardingField::DisplayName,
            display_name: Input::default(),
            email: Input::default(),
            imap_host: Input::new(defaults.imap_host),
            imap_port: Input::new(defaults.imap_port.to_string()),
            imap_tls: defaults.imap_tls,
            smtp_host: Input::new(defaults.smtp_host),
            smtp_port: Input::new(defaults.smtp_port.to_string()),
            smtp_tls: defaults.smtp_tls,
            username: Input::default(),
            password: Input::default(),
            use_oauth2: false,
            client_id: Input::default(),
            client_secret: Input::default(),
            auth_code: Input::default(),
            oauth_pkce_verifier: None,
            oauth_state: None,
            oauth_auth_url: None,
            oauth_redirect_uri: "http://localhost:9876".to_string(),
            user_edited_imap: false,
            user_edited_smtp: false,
            detected_provider: None,
            last_preset_domain: None,
            keep_on_server: true,
        }
    }

    /// Build a `NewAccountForm` from the current state, validating numeric fields.
    pub fn to_form(&self) -> anyhow::Result<NewAccountForm> {
        let email = self.email.value().trim().to_string();
        if email.is_empty() {
            anyhow::bail!("Email is required");
        }
        let imap_host = self.imap_host.value().trim().to_string();
        if imap_host.is_empty() {
            anyhow::bail!("IMAP host is required");
        }
        let smtp_host = self.smtp_host.value().trim().to_string();
        if smtp_host.is_empty() {
            anyhow::bail!("SMTP host is required");
        }
        let imap_port: u16 = self
            .imap_port
            .value()
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("IMAP port must be a number"))?;
        let smtp_port: u16 = self
            .smtp_port
            .value()
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("SMTP port must be a number"))?;
        let username = if self.username.value().trim().is_empty() {
            email.clone()
        } else {
            self.username.value().trim().to_string()
        };
        if self.use_oauth2 {
            let client_id = self.client_id.value().trim().to_string();
            if client_id.is_empty() {
                anyhow::bail!("Client ID is required for OAuth2");
            }
            let code = self.auth_code.value().trim().to_string();
            if code.is_empty() {
                anyhow::bail!("Authorization code is required - complete the browser flow first");
            }
            let verifier = self.oauth_pkce_verifier.clone().unwrap_or_default();
            return Ok(NewAccountForm {
                display_name: self.display_name.value().trim().to_string(),
                email,
                imap_host,
                imap_port,
                imap_tls: self.imap_tls,
                smtp_host,
                smtp_port,
                smtp_tls: self.smtp_tls,
                username,
                password: String::new(),
                oauth_client_id: client_id,
                oauth_client_secret: self.client_secret.value().trim().to_string(),
                oauth_code: code,
                oauth_verifier: verifier,
                oauth_redirect_uri: self.oauth_redirect_uri.clone(),
                keep_on_server: self.keep_on_server,
            });
        }
        Ok(NewAccountForm {
            display_name: self.display_name.value().trim().to_string(),
            email,
            imap_host,
            imap_port,
            imap_tls: self.imap_tls,
            smtp_host,
            smtp_port,
            smtp_tls: self.smtp_tls,
            username,
            password: self.password.value().to_string(),
            oauth_client_id: String::new(),
            oauth_client_secret: String::new(),
            oauth_code: String::new(),
            oauth_verifier: String::new(),
            oauth_redirect_uri: String::new(),
            keep_on_server: self.keep_on_server,
        })
    }
}

impl Default for OnboardingState {
    fn default() -> Self {
        Self::new()
    }
}

/// Main application state.
pub struct App {
    /// Backing data source.
    pub data: Arc<dyn DataSource>,
    /// Currently focused pane.
    pub focus: Focus,
    /// Top-level mode.
    pub mode: Mode,
    /// Set when the event loop should exit.
    pub should_quit: bool,
    /// Account/folder rows in the sidebar.
    pub accounts: Vec<AccountView>,
    pub sidebar_account_idx: usize,
    pub sidebar_folder_idx: usize,
    /// When true, the sidebar highlight is on the account header (not a folder).
    pub sidebar_on_account: bool,
    /// Messages shown in the list (may be search-filtered).
    pub messages: Vec<Message>,
    /// Full current-folder messages (unfiltered).
    pub all_messages: Vec<Message>,
    pub message_idx: usize,
    /// First visible message index in the list pane (Ratatui table offset).
    pub list_offset: usize,
    /// First visible account/folder row index in the sidebar (Ratatui list offset).
    pub sidebar_offset: usize,
    pub current_body: Option<MessageBody>,
    /// Message id that `current_body` corresponds to (may lag behind `current_message()`
    /// while a list-scroll preview debounce is pending).
    pub current_body_id: Option<imt_core::MessageId>,
    /// Cached `html2text` output keyed by `(MessageId, wrap_width)`.
    pub(crate) rendered_body_cache: crate::ui::reader::RenderedBodyCache,
    pub reader_scroll: u16,
    pub status: String,
    pub search_input: Input,
    search_revision: u64,
    last_snapshot_revision: Option<u64>,
    search_due: Option<Instant>,
    preview_due: Option<Instant>,
    search_limit: u32,
    pub(crate) more_search_hits: bool,
    pub search_results: HashSet<imt_core::MessageId>,
    pub compose: Option<ComposeState>,
    pub last_error: Option<String>,
    /// Onboarding modal state.
    pub onboarding: Option<OnboardingState>,
    /// When true, HTML-only bodies are not rendered inline; user is invited to open in browser.
    pub html_external: bool,
    /// Browser command to spawn for HTML viewing. Empty falls back to `xdg-open`.
    pub browser: String,
    /// Tick counter, incremented every 250ms; drives the loading spinner.
    pub ticks: u64,
    /// Latest backend status string from `data.status()`.
    pub backend_status: String,
    /// Tick at which `status` was last set; status auto-clears after `STATUS_TTL_TICKS`.
    pub status_set_tick: u64,
    /// Current runtime settings.
    pub settings: crate::settings::Settings,
    /// Settings modal state, when open.
    pub settings_state: Option<SettingsState>,
    /// Account manager state, when open.
    pub accounts_state: Option<AccountsState>,
    /// Move-to-folder modal state, when open.
    pub move_state: Option<MoveState>,
    /// Tick at which the currently selected message was first viewed by the
    /// reader. Used to mark-as-read after `READ_DELAY_TICKS` ticks.
    pub message_view_started_tick: Option<u64>,
    /// Last message id whose view timer is being tracked.
    pub message_view_id: Option<imt_core::MessageId>,
    /// When set, the next onboarding save is interpreted as edit-of-existing
    /// rather than add-new.
    pub onboarding_edit_id: Option<imt_core::AccountId>,
    /// Tick at which the last auto-refresh fired.
    pub last_auto_refresh_tick: u64,
    /// Hook for the binary to persist settings; called whenever settings change.
    pub on_settings_changed: Option<std::sync::Arc<dyn Fn(&crate::settings::Settings) + Send + Sync>>,
    /// File picker modal state, when open.
    pub file_picker: Option<FilePickerState>,
    /// Attachment viewer modal state, when open.
    pub attachment_viewer: Option<AttachmentViewerState>,
    /// Inline HTML viewer: rendered text content and scroll offset.
    pub html_viewer: Option<(String, u16)>,
    /// Receiver for a pending background AI reply generation, if any.
    pub ai_rx: Option<std::sync::mpsc::Receiver<crate::ai::AiResult>>,
    /// True while an AI reply is being generated in the background.
    pub ai_generating: bool,
    /// Interactive menu/actions-bar navigation state, when in `Mode::Menu`.
    pub menu_state: Option<crate::menu::MenuState>,
    /// Width fraction of the sidebar (accounts) pane.
    pub sidebar_frac: f32,
    /// Width fraction of the message-list (inbox) pane.
    pub list_frac: f32,
    /// Last full frame rect (set during draw, used for mouse hit-testing).
    pub ui_frame: ratatui::layout::Rect,
    /// Last three-pane body rect (set during draw).
    pub ui_main: ratatui::layout::Rect,
    /// Last menu-bar / pane rects (set during draw, used for mouse hit-testing).
    pub ui_menu: ratatui::layout::Rect,
    pub ui_sidebar: ratatui::layout::Rect,
    pub ui_list: ratatui::layout::Rect,
    pub ui_reader: ratatui::layout::Rect,
    /// Active pane-divider drag (1 = sidebar|list, 2 = list|reader).
    pub pane_drag: Option<u8>,
    /// Thread view state, when open.
    pub thread_state: Option<ThreadState>,
    /// Number of messages in the current message's thread (>=1); drives the
    /// reader's thread hint. 0 = not computed / no message.
    pub current_thread_count: usize,
    /// When set, open the selected folder once `ticks` reaches this value
    /// (sidebar navigation debounce).
    folder_open_after_tick: Option<u64>,
    /// Debounced / retry-capped scheduler for on-demand IMAP body fetches.
    body_fetch: crate::body_fetch::BodyFetchScheduler,
}

/// What a sidebar row points at, for mouse hit-testing.
#[derive(Debug, PartialEq, Eq)]
enum SidebarTarget {
    /// Account header at this index.
    Account(usize),
    /// Folder (account index, folder index).
    Folder(usize, usize),
}

/// Thread (conversation) view modal state.
pub struct ThreadState {
    pub messages: Vec<Message>,
    pub selected: usize,
    pub scroll: u16,
}

/// Settings modal state.
pub struct SettingsState {
    pub field: crate::settings::SettingsField,
    pub auto_refresh_secs: tui_input::Input,
    pub browser: tui_input::Input,
    pub ai_model: tui_input::Input,
    pub draft: crate::settings::Settings,
}

impl SettingsState {
    pub fn from_settings(s: &crate::settings::Settings) -> Self {
        Self {
            field: crate::settings::SettingsField::AutoRefreshSecs,
            auto_refresh_secs: tui_input::Input::new(s.auto_refresh_secs.to_string()),
            browser: tui_input::Input::new(s.browser.clone()),
            ai_model: tui_input::Input::new(s.ai_model.clone()),
            draft: s.clone(),
        }
    }
}

/// Account manager state.
pub struct AccountsState {
    pub selected: usize,
    pub confirm_delete: Option<imt_core::AccountId>,
}

impl AccountsState {
    pub fn new() -> Self {
        Self { selected: 0, confirm_delete: None }
    }
}

impl Default for AccountsState {
    fn default() -> Self { Self::new() }
}

const STATUS_TTL_TICKS: u64 = 48; // ~12 seconds at 250ms tick
const READ_DELAY_TICKS: u64 = 12; // 3 seconds at 250ms tick
/// Delay before opening the highlighted sidebar folder (~250ms at 250ms tick).
const FOLDER_OPEN_DEBOUNCE_TICKS: u64 = 1;

/// Attachment viewer modal state.
pub enum AttachmentViewMode {
    /// Listing attachments to pick one.
    Listing { selected: usize },
    /// Showing the extracted text of a single attachment (text / PDF / DOCX).
    Viewing { idx: usize, content: String, scroll: u16 },
    /// Showing a decoded image rendered as half-block cells.
    ViewingImage { idx: usize, image: std::sync::Arc<image::DynamicImage> },
}

pub struct AttachmentViewerState {
    pub attachments: Vec<imt_core::Attachment>,
    pub mode: AttachmentViewMode,
    /// Download destination chosen by user (for save action).
    pub save_dest: Option<std::path::PathBuf>,
    /// Mode to return to when the viewer is fully closed (Normal, or Thread when
    /// opened from the conversation view).
    pub return_mode: Mode,
}

/// Move-to-folder modal state.
pub struct MoveState {
    pub message_id: imt_core::MessageId,
    pub folders: Vec<imt_core::Folder>,
    pub selected: usize,
}

/// A single filesystem entry shown in the file picker.
pub struct FileEntry {
    pub name: String,
    pub path: std::path::PathBuf,
    pub is_dir: bool,
    pub size: u64,
}

/// State for the file picker modal.
pub struct FilePickerState {
    pub current_dir: std::path::PathBuf,
    pub entries: Vec<FileEntry>,
    pub selected_idx: usize,
    pub picked: Vec<std::path::PathBuf>,
}

impl FilePickerState {
    pub fn new() -> Self {
        let home = std::env::var("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("/"));
        let mut s = Self {
            current_dir: home,
            entries: Vec::new(),
            selected_idx: 0,
            picked: Vec::new(),
        };
        s.reload();
        s
    }

    pub fn reload(&mut self) {
        self.entries = read_dir_entries(&self.current_dir);
        self.selected_idx = 0;
    }
}

fn read_dir_entries(dir: &std::path::Path) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            let meta = entry.metadata().ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let name = path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if name.starts_with('.') { continue; }
            entries.push(FileEntry { name, path, is_dir, size });
        }
    }
    entries.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    entries
}

pub fn is_viewable_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/typescript"
                | "application/x-sh"
                | "application/x-python"
                | "application/toml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/sql"
                | "application/graphql"
                | "application/ld+json"
        )
}

pub fn is_viewable_by_name(filename: &str) -> bool {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    matches!(
        ext.as_str(),
        "txt" | "md" | "markdown" | "log" | "csv" | "json" | "xml" | "yaml" | "yml"
            | "toml" | "html" | "htm" | "css" | "js" | "ts" | "sh" | "bash" | "zsh"
            | "py" | "rb" | "go" | "rs" | "c" | "h" | "cpp" | "java" | "kt" | "swift"
            | "sql" | "graphql" | "ini" | "cfg" | "conf" | "env" | "diff" | "patch"
            | "gitignore" | "dockerfile" | "makefile"
    )
}

pub fn is_viewable(mime: &str, filename: &str) -> bool {
    is_viewable_mime(mime) || is_viewable_by_name(filename)
}

fn mime_for_path(path: &std::path::Path) -> String {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "txt" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }.to_string()
}

impl App {
    /// Whether the backend is currently doing work (sync / connect / refresh / fetch / command queue).
    pub fn is_busy(&self) -> bool {
        let s = self.backend_status.to_lowercase();
        s.split('·').map(str::trim).any(|part| {
            part.starts_with("sync")
                || part == "connecting"
                || part.starts_with("refresh")
                || part.starts_with("fetch")
                || part.starts_with("send")
                || part.starts_with("sav")
                || part.starts_with("mov")
                || part.starts_with("empty")
                || part.starts_with("updat")
                || part.starts_with("add")
                || part.starts_with("delet")
        })
    }
    fn sync_backend_status(&mut self) {
        self.backend_status = self.data.status();
    }
    /// Single-character spinner frame for "loading" states.
    pub fn spinner_frame(&self) -> char {
        const FRAMES: &[char] = &['\u{280B}', '\u{2819}', '\u{2839}', '\u{2838}', '\u{283C}', '\u{2834}', '\u{2826}', '\u{2827}', '\u{2807}', '\u{280F}'];
        FRAMES[(self.ticks as usize) % FRAMES.len()]
    }
    /// Set the transient status line; the message decays automatically.
    pub fn set_status(&mut self, s: impl Into<String>) {
        self.status = s.into();
        self.status_set_tick = self.ticks;
    }
    /// Clear the transient status line.
    pub fn clear_status(&mut self) {
        self.status.clear();
    }
}

impl App {
    /// Build a new `App` from a data source.
    pub fn new(data: Arc<dyn DataSource>) -> Self {
        let accounts_raw = data.accounts();
        let accounts: Vec<AccountView> = accounts_raw
            .into_iter()
            .enumerate()
            .map(|(i, a)| {
                let folders = data.folders(a.id);
                AccountView { account: a, folders, expanded: i == 0 }
            })
            .collect();

        let initial_folder_idx = accounts
            .first()
            .and_then(|a| a.folders.iter().position(|f| f.role == imt_core::FolderRole::Inbox))
            .unwrap_or(0);

        let mut app = Self {
            data,
            focus: Focus::MessageList,
            mode: Mode::Normal,
            should_quit: false,
            accounts,
            sidebar_account_idx: 0,
            sidebar_folder_idx: initial_folder_idx,
            sidebar_on_account: false,
            messages: Vec::new(),
            all_messages: Vec::new(),
            message_idx: 0,
            list_offset: 0,
            sidebar_offset: 0,
            current_body: None,
            current_body_id: None,
            rendered_body_cache: crate::ui::reader::RenderedBodyCache::default(),
            reader_scroll: 0,
            status: String::new(),
            search_input: Input::default(),
            search_revision: 0,
            last_snapshot_revision: None,
            search_due: None,
            preview_due: None,
            search_limit: SEARCH_PAGE_SIZE,
            more_search_hits: false,
            search_results: HashSet::new(),
            compose: None,
            last_error: None,
            onboarding: None,
            html_external: false,
            browser: String::new(),
            ticks: 0,
            backend_status: String::new(),
            status_set_tick: 0,
            settings: crate::settings::Settings::default(),
            settings_state: None,
            accounts_state: None,
            move_state: None,
            message_view_started_tick: None,
            message_view_id: None,
            onboarding_edit_id: None,
            last_auto_refresh_tick: 0,
            on_settings_changed: None,
            file_picker: None,
            attachment_viewer: None,
            html_viewer: None,
            ai_rx: None,
            ai_generating: false,
            menu_state: None,
            sidebar_frac: 0.20,
            list_frac: 0.35,
            ui_frame: ratatui::layout::Rect::default(),
            ui_main: ratatui::layout::Rect::default(),
            ui_menu: ratatui::layout::Rect::default(),
            ui_sidebar: ratatui::layout::Rect::default(),
            ui_list: ratatui::layout::Rect::default(),
            ui_reader: ratatui::layout::Rect::default(),
            pane_drag: None,
            thread_state: None,
            current_thread_count: 0,
            folder_open_after_tick: None,
            body_fetch: crate::body_fetch::BodyFetchScheduler::default(),
        };
        app.refresh_messages();
        if app.accounts.is_empty() {
            app.open_onboarding();
        }
        app
    }

    /// Toggle external HTML viewer mode and configure the browser command.
    /// An empty `browser` falls back to `xdg-open`.
    pub fn set_html_external(&mut self, on: bool, browser: String) {
        self.html_external = on;
        self.browser = browser;
    }

    /// Apply a complete `Settings` value to the running app.
    pub fn apply_settings(&mut self, s: crate::settings::Settings) {
        self.html_external = s.html_external;
        self.browser = s.browser.clone();
        crate::theme::apply(s.theme);
        self.sidebar_frac = s.sidebar_frac.clamp(0.1, 0.6);
        self.list_frac = s.list_frac.clamp(0.1, 0.7);
        self.settings = s;
    }

    /// Persist layout preferences (pane fractions + compose geometry) to disk.
    fn save_layout_prefs(&mut self) {
        self.settings.sidebar_frac = self.sidebar_frac;
        self.settings.list_frac = self.list_frac;
        if let Some(area) = self.compose.as_ref().and_then(|c| c.area) {
            self.settings.compose_geom = Some(crate::settings::WindowGeom::from_rect(area));
        }
        if let Some(cb) = self.on_settings_changed.clone() {
            cb(&self.settings);
        }
    }

    /// Install a compose modal, restoring the saved window geometry if any.
    fn install_compose(&mut self, mut state: ComposeState) {
        if let Some(g) = self.settings.compose_geom {
            state.area = Some(g.to_rect());
        }
        self.compose = Some(state);
        self.mode = Mode::Compose;
    }

    /// Open the settings modal.
    pub fn open_settings(&mut self) {
        self.settings_state = Some(SettingsState::from_settings(&self.settings));
        self.mode = crate::keymap::Mode::Settings;
    }

    /// Open the account manager modal.
    pub fn open_accounts(&mut self) {
        self.accounts_state = Some(AccountsState::new());
        self.mode = crate::keymap::Mode::Accounts;
    }

    /// Open the onboarding modal with a fresh form.
    pub fn open_onboarding(&mut self) {
        self.onboarding = Some(OnboardingState::new());
        self.mode = Mode::Onboarding;
        self.last_error = None;
    }

    /// The currently selected account, if any.
    pub fn current_account(&self) -> Option<&Account> {
        self.accounts.get(self.sidebar_account_idx).map(|a| &a.account)
    }

    /// The currently selected folder, if any.
    pub fn current_folder(&self) -> Option<&Folder> {
        self.accounts
            .get(self.sidebar_account_idx)
            .and_then(|a| a.folders.get(self.sidebar_folder_idx))
    }

    /// The currently selected message, if any.
    pub fn current_message(&self) -> Option<&Message> {
        self.messages.get(self.message_idx)
    }

    /// Folder name for a list row when browsing an account-wide (cross-folder) corpus.
    /// `None` when a single folder is selected — the pane title already names it.
    pub fn list_folder_label(&self, folder_id: FolderId) -> Option<&str> {
        if !self.sidebar_on_account {
            return None;
        }
        self.accounts
            .get(self.sidebar_account_idx)?
            .folders
            .iter()
            .find(|f| f.id == folder_id)
            .map(|f| f.name.as_str())
    }

    /// Title for the message-list pane (folder name, or account + all folders).
    pub fn list_pane_title(&self) -> String {
        let unread = self.messages.iter().filter(|m| m.is_unread()).count();
        if self.sidebar_on_account {
            let name = self
                .current_account()
                .map(|a| a.display_name.as_str())
                .unwrap_or("account");
            return format!(" {name} — all folders ({unread} unread) ");
        }
        match self.current_folder() {
            Some(folder) => {
                let loading_more = self.data.is_loading_more(folder.id);
                crate::ui::list::format_list_title(
                    &folder.name,
                    unread,
                    self.all_messages.len(),
                    folder.message_count as usize,
                    loading_more,
                    self.spinner_frame(),
                )
            }
            None => " (no folder) ".to_string(),
        }
    }

    /// Non-blocking check for a finished background AI reply; inserts it at the
    /// compose body cursor when it arrives.
    fn poll_ai_reply(&mut self) {
        if !self.ai_generating {
            return;
        }
        let received = match self.ai_rx.as_ref() {
            Some(rx) => match rx.try_recv() {
                Ok(result) => Some(Ok(result)),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(())),
            },
            None => Some(Err(())),
        };
        let Some(outcome) = received else { return };
        self.ai_generating = false;
        self.ai_rx = None;
        match outcome {
            Ok(Ok(reply)) => {
                if let Some(c) = self.compose.as_mut() {
                    // Replace the user's typed notes with the generated reply so the
                    // notes aren't duplicated; keep the quoted thread below it.
                    let body_text = c.body.lines().join("\n");
                    let (_notes, quoted) = crate::ai::split_notes_and_quote(&body_text);
                    let mut new_body = reply.text.trim().to_string();
                    if !quoted.trim().is_empty() {
                        new_body.push_str("\n\n");
                        new_body.push_str(quoted.trim_start_matches('\n'));
                    }
                    c.field = ComposeField::Body;
                    c.set_body_text(&new_body);
                    c.rewrap_body();
                    // Attach any files the model generated.
                    let mut added = 0;
                    for path in &reply.attachments {
                        if c.draft.attachments.iter().any(|a| &a.path == path) {
                            continue;
                        }
                        let filename = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("file")
                            .to_string();
                        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                        let mime_type = mime_for_path(path);
                        c.draft.attachments.push(imt_core::draft::DraftAttachment {
                            filename,
                            mime_type,
                            path: path.clone(),
                            size,
                        });
                        added += 1;
                    }
                    if added > 0 {
                        self.set_status(format!("AI reply inserted ({added} file(s) attached)"));
                    } else {
                        self.set_status("AI reply inserted");
                    }
                } else {
                    self.set_status("AI reply ready (compose closed)");
                }
            }
            Ok(Err(e)) => self.set_status(format!("AI: {e}")),
            Err(()) => self.set_status("AI generation failed"),
        }
    }

    fn maybe_mark_read_after_dwell(&mut self) {
        if !self.settings.mark_read_on_open {
            return;
        }
        if self.focus != Focus::Reader {
            self.message_view_started_tick = None;
            self.message_view_id = None;
            return;
        }
        let current_id = self.current_message().map(|m| m.id);
        let unread = self.current_message().map(|m| m.is_unread()).unwrap_or(false);
        if !unread || current_id.is_none() {
            self.message_view_started_tick = None;
            self.message_view_id = None;
            return;
        }
        if self.message_view_id != current_id {
            self.message_view_id = current_id;
            self.message_view_started_tick = Some(self.ticks);
            return;
        }
        if let (Some(start), Some(id)) = (self.message_view_started_tick, current_id) {
            if self.ticks.saturating_sub(start) >= READ_DELAY_TICKS {
                self.data.mark_read(id);
                self.message_view_started_tick = None;
            }
        }
    }

    /// Refresh the message list from the sidebar scope (folder or whole account).
    pub fn refresh_messages(&mut self) {
        self.reload_message_corpus();
        self.apply_message_filter();
    }

    /// Messages for the current sidebar selection (folder, or all folders of the account).
    fn scoped_messages(&self) -> Vec<Message> {
        if self.sidebar_on_account {
            let Some(acc) = self.accounts.get(self.sidebar_account_idx) else {
                return Vec::new();
            };
            let mut msgs = Vec::new();
            for f in &acc.folders {
                msgs.extend(self.data.messages(f.id));
            }
            msgs.sort_by(|a, b| b.internal_date.cmp(&a.internal_date).then_with(|| a.id.0.cmp(&b.id.0)));
            return msgs;
        }
        match self.current_folder() {
            Some(f) => self.data.messages(f.id),
            None => Vec::new(),
        }
    }

    /// Load `all_messages` from the current sidebar selection.
    fn reload_message_corpus(&mut self) {
        self.all_messages = self.scoped_messages();
    }

    /// True when `/` has an effective filter (text and/or date bounds), including after Enter.
    pub fn message_filter_active(&self) -> bool {
        let q = self.search_input.value();
        if q.is_empty() {
            return false;
        }
        !imt_core::is_empty_search(&imt_core::parse_search_query(q))
    }

    /// Clear the search query and restore the full scoped corpus.
    fn clear_message_filter(&mut self) {
        self.search_input = Input::default();
        self.search_results.clear();
        self.apply_message_filter();
    }

    fn search_page(&mut self, offset: u32, limit: u32) -> Vec<Message> {
        let account = self.current_account().map(|a| a.id);
        let folder = if self.sidebar_on_account { None } else { self.current_folder().map(|f| f.id) };
        let mut hits = self.data.search_messages(
            account, folder, self.search_input.value(), limit + 1, offset,
        );
        self.more_search_hits = hits.len() > limit as usize;
        hits.truncate(limit as usize);
        hits
    }

    /// Search the current scope, retaining the loaded pages on refresh.
    /// Empty query (or only ignored bad tokens) shows the full corpus.
    /// Keeps the previously selected message when it still appears in the filtered list.
    fn apply_message_filter(&mut self) {
        self.search_due = None;
        let selected_id = self.current_message().map(|m| m.id);
        let prev_idx = self.message_idx;
        let q = self.search_input.value();
        let parsed = imt_core::parse_search_query(q);
        if q.is_empty() || imt_core::is_empty_search(&parsed) {
            self.search_results.clear();
            self.more_search_hits = false;
            self.search_limit = SEARCH_PAGE_SIZE;
            self.messages = self.all_messages.clone();
        } else {
            self.search_revision = self.data.search_revision();
            self.messages = self.search_page(0, self.search_limit);
            self.search_results = self.messages.iter().map(|m| m.id).collect();
        }
        self.message_idx = selected_id
            .and_then(|id| self.messages.iter().position(|m| m.id == id))
            .unwrap_or_else(|| prev_idx.min(self.messages.len().saturating_sub(1)));
        if self.list_offset > 0 && self.list_offset >= self.messages.len() {
            self.list_offset = self.messages.len().saturating_sub(1);
        }
        self.refresh_body();
    }

    /// After the user selects a folder: request sync if stale, then load envelopes.
    fn open_selected_folder(&mut self) {
        self.folder_open_after_tick = None;
        if let Some(folder) = self.current_folder() {
            if folder.is_stale() {
                let account = folder.account_id;
                let id = folder.id;
                self.data.refresh(Some(account), Some(id));
            }
        }
        self.refresh_messages();
    }

    /// Schedule opening the highlighted folder after a short pause (skimming).
    fn schedule_open_selected_folder(&mut self) {
        self.folder_open_after_tick =
            Some(self.ticks.saturating_add(FOLDER_OPEN_DEBOUNCE_TICKS));
    }

    /// Open a pending debounced folder selection once the pause has elapsed.
    fn maybe_open_pending_folder(&mut self) {
        let Some(deadline) = self.folder_open_after_tick else {
            return;
        };
        if self.ticks >= deadline {
            self.open_selected_folder();
        }
    }

    /// True while a debounced list-scroll preview refresh is still pending.
    pub fn has_pending_preview(&self) -> bool {
        self.preview_due.is_some()
    }

    /// Await completion of any in-flight background HTML body render.
    pub async fn wait_for_html_render(&mut self) {
        self.rendered_body_cache.wait_ready().await;
    }

    /// Schedule a debounced reader preview refresh after list navigation.
    fn schedule_preview(&mut self) {
        self.preview_due = Some(Instant::now() + PREVIEW_DEBOUNCE);
        self.reschedule_body_fetch();
    }

    /// Immediately apply any pending debounced reader preview before actions that
    /// depend on `current_body`.
    fn flush_pending_preview(&mut self) {
        if self.preview_due.take().is_some() {
            self.refresh_body();
        }
    }

    fn refresh_body(&mut self) {
        self.preview_due = None;
        let msg = self.current_message().cloned();
        let cur = msg.as_ref().map(|m| m.id);
        self.current_body_id = cur;
        self.current_body = msg.as_ref().and_then(|m| {
            self.data
                .message_body(m.id)
                .or_else(|| m.body.clone())
                .or_else(|| {
                    if self.search_results.contains(&m.id) {
                        self.data.stored_search_body(m.id)
                    } else {
                        None
                    }
                })
        });
        self.rendered_body_cache.invalidate();
        self.reader_scroll = 0;
        self.current_thread_count = cur.map(|id| self.data.thread_count(id)).unwrap_or(0);
        self.reschedule_body_fetch();
    }

    /// Immediately request the body for the currently selected message if uncached.
    fn request_current_body_now(&mut self) {
        if self.current_body.is_some() {
            self.body_fetch.clear_pending();
            return;
        }
        if let Some(id) = self.current_message().map(|m| m.id) {
            self.body_fetch.request_now(id);
            self.data.request_body(id);
            self.sync_backend_status();
        }
    }

    /// Fetch body only when the user is viewing a message (list/reader or thread)
    /// and that selection has no cache.
    fn reschedule_body_fetch(&mut self) {
        let want = self.body_fetch_target();
        self.body_fetch.schedule(want, Instant::now());
    }

    /// Message id that should get an IMAP body fetch, if any.
    fn body_fetch_target(&self) -> Option<imt_core::MessageId> {
        if self.mode == Mode::Thread {
            let ts = self.thread_state.as_ref()?;
            let m = ts.messages.get(ts.selected)?;
            let cached = self
                .data
                .message_body(m.id)
                .or_else(|| m.body.clone());
            return if cached.is_none() { Some(m.id) } else { None };
        }
        if matches!(self.focus, Focus::MessageList | Focus::Reader) && self.current_body.is_none()
        {
            return self.current_message().map(|m| m.id);
        }
        None
    }

    /// Earliest wall-clock deadline among active debounced timers (search / preview / body fetch).
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.search_due,
            self.preview_due,
            self.body_fetch.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Fire any debounced timers whose deadline has elapsed.
    pub fn poll_deadlines(&mut self) {
        self.poll_deadlines_at(Instant::now());
    }

    pub(crate) fn poll_deadlines_at(&mut self, now: Instant) {
        if self.search_due.is_some_and(|due| now >= due) {
            self.run_search();
        }
        if self.preview_due.is_some_and(|due| now >= due) {
            self.preview_due = None;
            self.refresh_body();
        }
        self.maybe_request_pending_body_at(now);
        self.maybe_rearm_body_fetch_at(now);
    }

    /// Fire a pending body fetch once the debounce pause has elapsed.
    fn maybe_request_pending_body_at(&mut self, now: Instant) {
        let target = self.body_fetch_target();
        if let Some(id) = self.body_fetch.take_due(target, now) {
            self.data.request_body(id);
            self.sync_backend_status();
        }
    }

    /// After a fetch cleared without a body, schedule another attempt (capped).
    fn maybe_rearm_body_fetch_at(&mut self, now: Instant) {
        let target = self.body_fetch_target();
        let in_flight = target.is_some_and(|id| self.data.is_body_fetch_in_flight(id));
        self.body_fetch.rearm_if_needed(target, in_flight, now);
    }

    /// Periodic tick (every 250ms). Pulls fresh state from the data source so
    /// background sync events become visible without manual interaction.
    pub fn tick(&mut self) {
        self.ticks = self.ticks.wrapping_add(1);
        self.poll_deadlines();
        self.maybe_open_pending_folder();
        self.sync_backend_status();
        self.poll_ai_reply();
        // Drain one notification per tick and surface it as a toast.
        if self.status.is_empty() {
            if let Some(notif) = self.data.pop_notification() {
                self.set_status(notif);
            }
        }
        if !self.status.is_empty() && self.ticks.saturating_sub(self.status_set_tick) >= STATUS_TTL_TICKS {
            self.status.clear();
        }
        self.maybe_mark_read_after_dwell();
        if self.settings.auto_refresh_secs > 0 {
            let interval_ticks = (self.settings.auto_refresh_secs as u64) * 4;
            if self.ticks.saturating_sub(self.last_auto_refresh_tick) >= interval_ticks {
                self.last_auto_refresh_tick = self.ticks;
                // Current folder only — never SyncAll (Gmail-scale accounts).
                if let (Some(acc), Some(folder)) = (
                    self.current_account().map(|a| a.id),
                    self.current_folder().map(|f| f.id),
                ) {
                    self.data.refresh_background(Some(acc), Some(folder));
                }
            }
        }
        let snap_rev = self.data.snapshot_revision();
        let snapshot_changed = snap_rev == 0 || self.last_snapshot_revision != Some(snap_rev);
        if snapshot_changed {
            if snap_rev != 0 {
                self.last_snapshot_revision = Some(snap_rev);
            }
            let new_accounts = self.data.accounts();
            let accounts_changed = new_accounts.len() != self.accounts.len()
                || new_accounts
                    .iter()
                    .zip(self.accounts.iter())
                    .any(|(a, av)| a.id != av.account.id);
            if accounts_changed {
                let prev_expanded: std::collections::HashMap<imt_core::AccountId, bool> = self
                    .accounts
                    .iter()
                    .map(|av| (av.account.id, av.expanded))
                    .collect();
                self.accounts = new_accounts
                    .into_iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let folders = self.data.folders(a.id);
                        let expanded = prev_expanded.get(&a.id).copied().unwrap_or(i == 0);
                        AccountView { account: a, folders, expanded }
                    })
                    .collect();
            } else {
                for av in self.accounts.iter_mut() {
                    av.folders = self.data.folders(av.account.id);
                }
            }

            if self.sidebar_account_idx >= self.accounts.len() {
                self.sidebar_account_idx = self.accounts.len().saturating_sub(1);
            }
            if let Some(a) = self.accounts.get(self.sidebar_account_idx) {
                if self.sidebar_folder_idx >= a.folders.len() {
                    self.sidebar_folder_idx = a.folders.len().saturating_sub(1);
                }
            }
            self.clamp_sidebar_offset();

            {
                let new_msgs = self.scoped_messages();
                let len_changed = new_msgs.len() != self.all_messages.len();
                let head_changed = !len_changed
                    && new_msgs.first().map(|m| m.id) != self.all_messages.first().map(|m| m.id);
                let flags_changed = !len_changed
                    && !head_changed
                    && new_msgs
                        .iter()
                        .zip(self.all_messages.iter())
                        .any(|(a, b)| a.flags != b.flags);
                let search_changed = self.message_filter_active()
                    && self.search_revision != self.data.search_revision();
                if len_changed || head_changed || flags_changed || search_changed {
                    // `apply_message_filter` keeps selection by id (or near prev idx).
                    self.all_messages = new_msgs;
                    if self.search_due.is_none() {
                        self.apply_message_filter();
                    }
                }
            }
        }

        if self.preview_due.is_none() && self.current_body.is_none() {
            if let Some(m) = self.current_message() {
                if let Some(body) = self
                    .data
                    .message_body(m.id)
                    .or_else(|| m.body.clone())
                {
                    self.current_body_id = Some(m.id);
                    self.current_body = Some(body);
                    self.rendered_body_cache.invalidate();
                    self.body_fetch.clear();
                }
            }
        }
        self.maybe_request_pending_body_at(Instant::now());
    }

    /// Handle a raw key event.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if self.mode == Mode::Menu {
            self.handle_menu_key(key);
            return;
        }
        if self.mode == Mode::FilePicker {
            if let Some(action) = map_key(self.focus, self.mode, key) {
                self.dispatch(action);
            }
            return;
        }
        if self.mode == Mode::Compose {
            // The "Instruction or Context" dialog captures all input while open.
            let dialog_open = self.compose.as_ref().map(|c| c.instruction.is_some()).unwrap_or(false);
            if dialog_open {
                match key.code {
                    crossterm::event::KeyCode::Esc => {
                        if let Some(c) = self.compose.as_mut() {
                            c.instruction = None;
                        }
                        self.set_status("Instruction cancelled");
                    }
                    crossterm::event::KeyCode::Enter => {
                        let instr = self
                            .compose
                            .as_mut()
                            .and_then(|c| c.instruction.take())
                            .map(|i| i.value().to_string())
                            .unwrap_or_default();
                        self.ai_generate_reply(instr);
                    }
                    _ => {
                        if let Some(inp) = self.compose.as_mut().and_then(|c| c.instruction.as_mut()) {
                            inp.handle_event(&crossterm::event::Event::Key(key));
                        }
                    }
                }
                return;
            }
            if let Some(action) = map_key(self.focus, self.mode, key) {
                self.dispatch(action);
                return;
            }
            if let Some(c) = self.compose.as_mut() {
                match c.field {
                    ComposeField::To => { c.to.handle_event(&crossterm::event::Event::Key(key)); }
                    ComposeField::Cc => { c.cc.handle_event(&crossterm::event::Event::Key(key)); }
                    ComposeField::Bcc => { c.bcc.handle_event(&crossterm::event::Event::Key(key)); }
                    ComposeField::Subject => { c.subject.handle_event(&crossterm::event::Event::Key(key)); }
                    ComposeField::Body => { c.body.input(key); c.wrap_live(); }
                    ComposeField::From => {
                        if matches!(key.code, crossterm::event::KeyCode::Left) && c.field == ComposeField::From {
                            if c.from_idx > 0 { c.from_idx -= 1; }
                        }
                        if matches!(key.code, crossterm::event::KeyCode::Right) && c.field == ComposeField::From {
                            if c.from_idx + 1 < self.accounts.len() { c.from_idx += 1; }
                        }
                    }
                    ComposeField::Attachments => {
                        match key.code {
                            crossterm::event::KeyCode::Delete | crossterm::event::KeyCode::Backspace => {
                                if let Some(c) = self.compose.as_mut() {
                                    if !c.draft.attachments.is_empty() {
                                        c.draft.attachments.pop();
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            return;
        }
        if self.mode == Mode::Search {
            if let Some(action) = map_key(self.focus, self.mode, key) {
                self.dispatch(action);
                return;
            }
            let previous = self.search_input.value().to_owned();
            self.search_input.handle_event(&crossterm::event::Event::Key(key));
            if previous != self.search_input.value() {
                self.search_limit = SEARCH_PAGE_SIZE;
                self.search_due = Some(Instant::now() + SEARCH_DEBOUNCE);
            }
            return;
        }
        if self.mode == Mode::Settings {
            if let Some(action) = map_key(self.focus, self.mode, key) {
                self.dispatch(action);
                return;
            }
            if let Some(s) = self.settings_state.as_mut() {
                use crate::settings::SettingsField;
                let evt = crossterm::event::Event::Key(key);
                match s.field {
                    SettingsField::AutoRefreshSecs => {
                        if accept_numeric(key) { s.auto_refresh_secs.handle_event(&evt); }
                    }
                    SettingsField::Browser => { s.browser.handle_event(&evt); }
                    SettingsField::AiModel => { s.ai_model.handle_event(&evt); }
                    _ => {}
                }
            }
            return;
        }
        if self.mode == Mode::Info {
            if let Some(action) = map_key(self.focus, self.mode, key) {
                self.dispatch(action);
            }
            return;
        }
        if self.mode == Mode::Accounts || self.mode == Mode::Move {
            if let Some(action) = map_key(self.focus, self.mode, key) {
                self.dispatch(action);
            }
            return;
        }
        if self.mode == Mode::Onboarding {
            if let Some(action) = map_key(self.focus, self.mode, key) {
                self.dispatch(action);
                return;
            }
            if let Some(o) = self.onboarding.as_mut() {
                let evt = crossterm::event::Event::Key(key);
                let mut email_changed = false;
                match o.field {
                    OnboardingField::DisplayName => { o.display_name.handle_event(&evt); }
                    OnboardingField::Email => {
                        o.email.handle_event(&evt);
                        email_changed = true;
                    }
                    OnboardingField::ImapHost => {
                        o.imap_host.handle_event(&evt);
                        o.user_edited_imap = true;
                    }
                    OnboardingField::ImapPort => {
                        if accept_numeric(key) {
                            o.imap_port.handle_event(&evt);
                            o.user_edited_imap = true;
                        }
                    }
                    OnboardingField::SmtpHost => {
                        o.smtp_host.handle_event(&evt);
                        o.user_edited_smtp = true;
                    }
                    OnboardingField::SmtpPort => {
                        if accept_numeric(key) {
                            o.smtp_port.handle_event(&evt);
                            o.user_edited_smtp = true;
                        }
                    }
                    OnboardingField::Username => { o.username.handle_event(&evt); }
                    OnboardingField::Password => { o.password.handle_event(&evt); }
                    OnboardingField::ClientId => { o.client_id.handle_event(&evt); }
                    OnboardingField::ClientSecret => { o.client_secret.handle_event(&evt); }
                    OnboardingField::AuthCode => { o.auth_code.handle_event(&evt); }
                    OnboardingField::KeepOnServer => {
                        // Space toggles the checkbox (←/→ also cycle it).
                        if matches!(key.code, crossterm::event::KeyCode::Char(' ')) {
                            o.keep_on_server = !o.keep_on_server;
                        }
                    }
                    OnboardingField::ImapTls | OnboardingField::SmtpTls | OnboardingField::AuthType => {}
                }
                if email_changed {
                    self.maybe_apply_preset();
                }
            }
            return;
        }
        if let Some(action) = map_key(self.focus, self.mode, key) {
            self.dispatch(action);
        }
    }

    fn maybe_apply_preset(&mut self) {
        let o = match self.onboarding.as_mut() {
            Some(o) => o,
            None => return,
        };
        let email = o.email.value().to_string();
        let domain = email.split('@').nth(1).map(|s| s.to_ascii_lowercase());
        if domain == o.last_preset_domain {
            return;
        }
        if let Some(d) = domain.as_ref() {
            if let Some(preset) = preset_for(&email) {
                if !o.user_edited_imap {
                    o.imap_host = Input::new(preset.imap_host);
                    o.imap_port = Input::new(preset.imap_port.to_string());
                    o.imap_tls = preset.imap_tls;
                }
                if !o.user_edited_smtp {
                    o.smtp_host = Input::new(preset.smtp_host);
                    o.smtp_port = Input::new(preset.smtp_port.to_string());
                    o.smtp_tls = preset.smtp_tls;
                }
                o.detected_provider = Some(d.clone());
                o.last_preset_domain = Some(d.clone());
                return;
            }
        }
        o.detected_provider = None;
        o.last_preset_domain = domain;
    }

    /// Enter search mode with `query` and apply the filter immediately.
    pub fn set_search_query(&mut self, query: &str) {
        self.mode = Mode::Search;
        self.search_limit = SEARCH_PAGE_SIZE;
        self.search_input = Input::new(query.to_string());
        self.run_search();
    }

    fn run_search(&mut self) {
        self.apply_message_filter();
        let n = self.messages.len();
        let msg = if self.search_input.value().is_empty() {
            "Search".to_string()
        } else if n == 0 {
            "No matches".to_string()
        } else {
            format!("{} match{}", n, if n == 1 { "" } else { "es" })
        };
        self.set_status(msg);
    }

    /// Dispatch a high-level action.
    pub fn dispatch(&mut self, action: KeyAction) {
        if self.search_due.is_some() && !matches!(action, KeyAction::BackToList) {
            self.run_search();
        }
        match action {
            KeyAction::Quit => self.should_quit = true,
            KeyAction::Help => {
                self.mode = if self.mode == Mode::Help { Mode::Normal } else { Mode::Help };
            }
            KeyAction::FocusNext => self.focus_next(),
            KeyAction::FocusPrev => self.focus_prev(),
            KeyAction::PaneLeft => self.pane_left(),
            KeyAction::PaneRight => self.pane_right(),
            KeyAction::Up => self.move_up(),
            KeyAction::Down => self.move_down(),
            KeyAction::PageUp => self.page(-10),
            KeyAction::PageDown => self.page(10),
            KeyAction::Top => self.goto(0),
            KeyAction::Bottom => self.goto(usize::MAX),
            KeyAction::OpenMessage => self.open_message(),
            KeyAction::BackToList => self.back_to_list(),
            KeyAction::Compose => self.start_compose_new(),
            KeyAction::Reply => self.start_reply(false),
            KeyAction::ReplyAll => self.start_reply(true),
            KeyAction::Forward => self.start_forward(),
            KeyAction::Delete => self.delete_current(),
            KeyAction::EmptyTrash => self.empty_trash_current(),
            KeyAction::MarkAsSpam => self.mark_as_spam_current(),
            KeyAction::ToggleFlag => self.toggle_flag(),
            KeyAction::MarkRead => self.mark_read(),
            KeyAction::Search => {
                // Keep the current query so `/` refines a kept filter; Esc clears.
                self.mode = Mode::Search;
                self.status = "Search".into();
            }
            KeyAction::GotoFolder => {}
            KeyAction::NextAccount => self.cycle_account(1),
            KeyAction::PrevAccount => self.cycle_account(-1),
            KeyAction::Send => self.send_compose(),
            KeyAction::SaveDraft => self.save_compose_draft(),
            KeyAction::CancelCompose => {
                self.compose = None;
                self.mode = Mode::Normal;
                self.clear_status();
            }
            KeyAction::AddAttachment => {
                let mut picker = FilePickerState::new();
                if let Some(c) = self.compose.as_ref() {
                    picker.picked = c.draft.attachments.iter().map(|a| a.path.clone()).collect();
                }
                self.file_picker = Some(picker);
                self.mode = Mode::FilePicker;
            }
            KeyAction::FilePickerToggle => self.file_picker_toggle(),
            KeyAction::FilePickerParent => self.file_picker_parent(),
            KeyAction::FilePickerConfirm => self.file_picker_confirm(),
            KeyAction::FilePickerCancel => {
                self.file_picker = None;
                self.mode = Mode::Compose;
            }
            KeyAction::OpenOnboarding => self.open_onboarding(),
            KeyAction::SaveOnboarding => self.save_onboarding(),
            KeyAction::CancelOnboarding => {
                self.onboarding = None;
                self.mode = Mode::Normal;
                self.clear_status();
            }
            KeyAction::OnboardingCycleLeft => self.cycle_tls(-1),
            KeyAction::OnboardingCycleRight => self.cycle_tls(1),
            KeyAction::OpenHtmlViewer => self.open_html_viewer(),
            KeyAction::CloseHtmlViewer => {
                self.html_viewer = None;
                self.mode = Mode::Normal;
            }
            KeyAction::Refresh => {
                let acc = self.current_account().map(|a| a.id);
                let folder = self.current_folder().map(|f| f.id);
                self.data.refresh(acc, folder);
                self.set_status("refreshing...");
                let st = self.data.status();
                self.backend_status = if st.is_empty() { "refreshing".into() } else { st };
            }
            KeyAction::OpenSettings => self.open_settings(),
            KeyAction::CancelSettings => {
                self.settings_state = None;
                self.mode = Mode::Normal;
            }
            KeyAction::SaveSettings => self.save_settings(),
            KeyAction::SettingsToggle => self.toggle_setting_field(),
            KeyAction::ThemeCycleLeft => self.settings_cycle(-1),
            KeyAction::ThemeCycleRight => self.settings_cycle(1),
            KeyAction::OpenAccounts => self.open_accounts(),
            KeyAction::CloseAccounts => {
                self.accounts_state = None;
                self.mode = Mode::Normal;
            }
            KeyAction::AccountsEdit => self.edit_selected_account(),
            KeyAction::AccountsDelete => self.delete_selected_account(),
            KeyAction::AccountsAdd => {
                self.accounts_state = None;
                self.open_onboarding();
            }
            KeyAction::ToggleRead => self.toggle_read_current(),
            KeyAction::OpenMoveModal => self.open_move_modal(),
            KeyAction::MoveCancel => {
                self.move_state = None;
                self.mode = Mode::Normal;
            }
            KeyAction::MoveSelect => self.move_select(),
            KeyAction::OpenInfo => self.mode = Mode::Info,
            KeyAction::CloseInfo => self.mode = Mode::Normal,
            KeyAction::OpenAttachments => self.open_attachment_viewer(),
            KeyAction::AttachmentView => self.attachment_view_open(),
            KeyAction::AttachmentSave => self.attachment_save(),
            KeyAction::AttachmentClose => self.attachment_close(),
            KeyAction::AiGenerateReply => self.ai_generate_reply(String::new()),
            KeyAction::AiReplyWithInstructions => {
                if let Some(c) = self.compose.as_mut() {
                    c.instruction = Some(Input::default());
                }
            }
            KeyAction::OpenMenu => self.open_menu(),
            KeyAction::OpenThread => self.open_thread(),
            KeyAction::CloseThread => {
                self.thread_state = None;
                self.mode = Mode::Normal;
                self.reschedule_body_fetch();
            }
        }
    }

    /// Open the thread (conversation) view for the selected message.
    fn open_thread(&mut self) {
        let id = match self.current_message() {
            Some(m) => m.id,
            None => return,
        };
        let messages = self.data.thread(id);
        if messages.len() <= 1 {
            self.set_status("No other messages in this conversation");
            return;
        }
        let selected = messages.iter().position(|m| m.id == id).unwrap_or(0);
        self.thread_state = Some(ThreadState { messages, selected, scroll: 0 });
        self.mode = Mode::Thread;
        self.reschedule_body_fetch();
    }

    /// Handle a raw mouse event (drag panes in normal mode, move/resize the
    /// compose window in compose mode).
    pub fn handle_mouse(&mut self, m: crossterm::event::MouseEvent) {
        use crossterm::event::{MouseButton, MouseEventKind};
        if self.mode == Mode::Compose {
            self.handle_compose_mouse(m);
            return;
        }
        if self.search_due.is_some() && matches!(m.kind, MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) {
            self.run_search();
        }
        match m.kind {
            MouseEventKind::ScrollUp => self.scroll_at(m.column, m.row, -3),
            MouseEventKind::ScrollDown => self.scroll_at(m.column, m.row, 3),
            MouseEventKind::Down(MouseButton::Left) => {
                // Menu bar / open dropdown take priority (works from any non-modal
                // mode so the bar is clickable even while reading).
                if self.mouse_menu_down(m.column, m.row) {
                    return;
                }
                // A click on a pane boundary starts a divider drag; otherwise it
                // selects whatever was clicked in the panes.
                if let Some(d) = self.divider_hit(m.column, m.row) {
                    self.pane_drag = Some(d);
                } else if self.mode == Mode::Normal {
                    self.mouse_click(m.column, m.row);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(d) = self.pane_drag {
                    self.drag_divider(d, m.column);
                }
            }
            MouseEventKind::Up(_) => {
                if self.pane_drag.take().is_some() {
                    self.save_layout_prefs();
                }
            }
            _ => {}
        }
    }

    /// True if the point is inside `r`.
    fn rect_contains(r: ratatui::layout::Rect, col: u16, row: u16) -> bool {
        col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
    }

    /// Handle a left-press on the menu bar or an open dropdown. Returns true if
    /// the event was consumed (a menu was opened, an item run, or a menu closed).
    fn mouse_menu_down(&mut self, col: u16, row: u16) -> bool {
        use crate::menu::MENUS;
        // If a dropdown is open, a click inside it runs the item; a click
        // anywhere else (except switching menus, handled below) closes it.
        if self.mode == Mode::Menu {
            if let Some(ms) = self.menu_state {
                if ms.open {
                    if let Some(area) = crate::ui::menubar::dropdown_rect(self.ui_menu, self.ui_frame, ms.col) {
                        // Inner item rows sit one cell inside the bordered box.
                        let inner_top = area.y + 1;
                        let inner_bot = area.y + area.height.saturating_sub(1);
                        if col > area.x && col < area.x + area.width.saturating_sub(1)
                            && row >= inner_top && row < inner_bot
                        {
                            let idx = (row - inner_top) as usize;
                            if let Some(item) = MENUS.get(ms.col).and_then(|mn| mn.items.get(idx)) {
                                let action = item.action;
                                self.menu_state = None;
                                self.mode = Mode::Normal;
                                self.dispatch(action);
                                return true;
                            }
                        }
                    }
                }
            }
        }

        // A click on the menu-bar row itself.
        if row == self.ui_menu.y {
            if let Some(idx) = self.menu_hit(col) {
                let menu = &MENUS[idx];
                if menu.items.is_empty() {
                    if let Some(a) = menu.action {
                        self.menu_state = None;
                        self.mode = Mode::Normal;
                        self.dispatch(a);
                    }
                } else {
                    // Toggle this menu's dropdown.
                    let already = self.mode == Mode::Menu
                        && self.menu_state.map(|m| m.col == idx && m.open).unwrap_or(false);
                    if already {
                        self.menu_state = None;
                        self.mode = Mode::Normal;
                    } else {
                        self.menu_state = Some(crate::menu::MenuState { col: idx, open: true, item: 0 });
                        self.mode = Mode::Menu;
                    }
                }
                return true;
            }
            // Clicked an empty part of the bar - close any open menu.
            if self.mode == Mode::Menu {
                self.menu_state = None;
                self.mode = Mode::Normal;
            }
            return true;
        }

        // Click elsewhere while a menu is open closes it (click-away).
        if self.mode == Mode::Menu {
            self.menu_state = None;
            self.mode = Mode::Normal;
            return true;
        }
        false
    }

    /// Which top menu (if any) sits under column `col` on the menu bar.
    fn menu_hit(&self, col: u16) -> Option<usize> {
        use crate::menu::MENUS;
        let mut x = self.ui_menu.x;
        for (i, m) in MENUS.iter().enumerate() {
            let caret = if m.items.is_empty() { 0 } else { 2 };
            let w = m.label.chars().count() as u16 + 2 + caret;
            if col >= x && col < x + w {
                return Some(i);
            }
            x += w;
        }
        None
    }

    /// Handle a left-click in the panes (sidebar / list / reader).
    fn mouse_click(&mut self, col: u16, row: u16) {
        if Self::rect_contains(self.ui_sidebar, col, row) {
            match self.sidebar_target_at(row) {
                Some(SidebarTarget::Account(ai)) => {
                    self.sidebar_account_idx = ai;
                    self.sidebar_on_account = true;
                    self.toggle_account_expanded();
                    self.focus = Focus::Sidebar;
                    self.refresh_messages();
                }
                Some(SidebarTarget::Folder(ai, fi)) => {
                    self.sidebar_account_idx = ai;
                    self.sidebar_folder_idx = fi;
                    self.sidebar_on_account = false;
                    self.message_idx = 0;
                    self.list_offset = 0;
                    self.focus = Focus::MessageList;
                    self.open_selected_folder();
                }
                None => {}
            }
        } else if Self::rect_contains(self.ui_list, col, row) {
            if let Some(i) = self.message_at_row(row) {
                // Same path as Enter: account-wide hits switch the sidebar folder.
                self.message_idx = i;
                self.focus = Focus::MessageList;
                self.open_message();
            }
        } else if Self::rect_contains(self.ui_reader, col, row) {
            self.focus = Focus::Reader;
        }
    }

    /// Scroll the pane under the cursor by `delta` (lines/messages, sign = dir).
    fn scroll_at(&mut self, col: u16, row: u16, delta: i32) {
        if self.mode != Mode::Normal {
            return;
        }
        if Self::rect_contains(self.ui_reader, col, row) {
            if delta < 0 {
                self.reader_scroll = self.reader_scroll.saturating_sub((-delta) as u16);
            } else {
                self.reader_scroll = self.reader_scroll.saturating_add(delta as u16);
            }
        } else if Self::rect_contains(self.ui_list, col, row) {
            if self.messages.is_empty() {
                return;
            }
            let new = (self.message_idx as i32 + delta)
                .clamp(0, self.messages.len().saturating_sub(1) as i32) as usize;
            if new != self.message_idx {
                self.message_idx = new;
                self.schedule_preview();
            }
            if delta > 0 {
                self.maybe_load_more_messages();
            }
        } else if Self::rect_contains(self.ui_sidebar, col, row) {
            for _ in 0..delta.unsigned_abs() {
                if delta > 0 {
                    self.sidebar_down();
                } else {
                    self.sidebar_up();
                }
            }
        }
    }

    /// Flat count of account headers + expanded folder rows currently in the sidebar.
    fn sidebar_visible_row_count(&self) -> usize {
        self.accounts.iter().fold(0, |n, av| {
            n + 1 + if av.expanded { av.folders.len() } else { 0 }
        })
    }

    /// Keep `sidebar_offset` inside the current flat row range (same idea as `list_offset`).
    fn clamp_sidebar_offset(&mut self) {
        let n = self.sidebar_visible_row_count();
        if self.sidebar_offset > 0 && self.sidebar_offset >= n {
            self.sidebar_offset = n.saturating_sub(1);
        }
    }

    /// Map a screen row in the sidebar to an account header or a folder,
    /// mirroring the sidebar renderer's line order and scroll offset.
    fn sidebar_target_at(&self, row: u16) -> Option<SidebarTarget> {
        let inner_top = self.ui_sidebar.y + 1; // inside the top border
        // Bottom border row (and below) is not a target.
        let inner_bottom = self
            .ui_sidebar
            .y
            .saturating_add(self.ui_sidebar.height.saturating_sub(1));
        if row < inner_top || row >= inner_bottom {
            return None;
        }
        let mut visible_idx = 0usize;
        let mut r = inner_top;
        for (ai, av) in self.accounts.iter().enumerate() {
            if visible_idx >= self.sidebar_offset {
                if r >= inner_bottom {
                    return None;
                }
                if row == r {
                    return Some(SidebarTarget::Account(ai));
                }
                r += 1;
            }
            visible_idx += 1;
            if av.expanded {
                for fi in 0..av.folders.len() {
                    if visible_idx >= self.sidebar_offset {
                        if r >= inner_bottom {
                            return None;
                        }
                        if row == r {
                            return Some(SidebarTarget::Folder(ai, fi));
                        }
                        r += 1;
                    }
                    visible_idx += 1;
                }
            }
        }
        None
    }

    /// Map a screen row in the message list to a message index, accounting for
    /// the optional 2-line snippet rows and the current list scroll offset.
    fn message_at_row(&self, row: u16) -> Option<usize> {
        let inner_top = self.ui_list.y + 1; // inside the top border
        let inner_bottom = self
            .ui_list
            .y
            .saturating_add(self.ui_list.height.saturating_sub(1));
        if row < inner_top || row >= inner_bottom {
            return None;
        }
        let show_snippet = self.settings.show_snippet;
        let mut r = inner_top;
        for (i, m) in self.messages.iter().enumerate().skip(self.list_offset) {
            if r >= inner_bottom {
                break;
            }
            let h = if show_snippet && !m.snippet.is_empty() { 2 } else { 1 };
            let end = (r + h).min(inner_bottom);
            if row >= r && row < end {
                return Some(i);
            }
            r += h;
        }
        None
    }

    /// Which pane divider (1 = sidebar|list, 2 = list|reader) is at this cell.
    fn divider_hit(&self, col: u16, row: u16) -> Option<u8> {
        let main = self.ui_main;
        if main.width == 0 || row < main.y || row >= main.y + main.height {
            return None;
        }
        let (sw, lw, _) = crate::ui::layout::pane_widths(main.width, self.sidebar_frac, self.list_frac);
        let div1 = main.x + sw;
        let div2 = main.x + sw + lw;
        // 1-cell tolerance on either side of the boundary.
        if col + 1 >= div1 && col <= div1 + 1 {
            Some(1)
        } else if col + 1 >= div2 && col <= div2 + 1 {
            Some(2)
        } else {
            None
        }
    }

    fn drag_divider(&mut self, divider: u8, col: u16) {
        let main = self.ui_main;
        if main.width < 24 {
            return;
        }
        let total = main.width as f32;
        match divider {
            1 => {
                let w = col.saturating_sub(main.x).clamp(8, main.width.saturating_sub(16));
                self.sidebar_frac = w as f32 / total;
            }
            2 => {
                let (sw, _, _) = crate::ui::layout::pane_widths(main.width, self.sidebar_frac, self.list_frac);
                let lw = col
                    .saturating_sub(main.x + sw)
                    .clamp(8, main.width.saturating_sub(sw + 8));
                self.list_frac = lw as f32 / total;
            }
            _ => {}
        }
    }

    /// Handle a mouse event while the compose modal is open: drag the title bar
    /// to move, drag the bottom-right corner to resize (re-wrapping the body).
    fn handle_compose_mouse(&mut self, m: crossterm::event::MouseEvent) {
        use crossterm::event::{MouseButton, MouseEventKind};
        let frame = self.ui_frame;
        let area = match self.compose.as_ref().and_then(|c| c.area) {
            Some(a) => a,
            None => return,
        };
        let (col, row) = (m.column, m.row);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let on_corner = col + 1 >= area.x + area.width && col < area.x + area.width
                    && row + 1 >= area.y + area.height && row < area.y + area.height;
                let in_x = col >= area.x && col < area.x + area.width;
                if on_corner {
                    if let Some(c) = self.compose.as_mut() {
                        c.drag = Some(ComposeDrag::Resize);
                    }
                } else if row == area.y && in_x {
                    if let Some(c) = self.compose.as_mut() {
                        c.drag = Some(ComposeDrag::Move { off_x: col - area.x, off_y: row - area.y });
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let drag = self.compose.as_ref().and_then(|c| c.drag);
                match drag {
                    Some(ComposeDrag::Move { off_x, off_y }) => {
                        let max_x = frame.width.saturating_sub(area.width);
                        let max_y = frame.height.saturating_sub(area.height + 1);
                        let nx = col.saturating_sub(off_x).min(max_x);
                        let ny = row.saturating_sub(off_y).max(1).min(max_y.max(1));
                        if let Some(c) = self.compose.as_mut() {
                            c.area = Some(ratatui::layout::Rect { x: nx, y: ny, ..area });
                        }
                    }
                    Some(ComposeDrag::Resize) => {
                        let new_w = (col.saturating_sub(area.x) + 1)
                            .clamp(34, frame.width.saturating_sub(area.x).max(34));
                        let new_h = (row.saturating_sub(area.y) + 1)
                            .clamp(12, frame.height.saturating_sub(area.y).max(12));
                        if let Some(c) = self.compose.as_mut() {
                            c.area = Some(ratatui::layout::Rect { width: new_w, height: new_h, ..area });
                            c.rewrap_body();
                        }
                    }
                    None => {}
                }
            }
            MouseEventKind::Up(_) => {
                let was_dragging = if let Some(c) = self.compose.as_mut() {
                    if matches!(c.drag, Some(ComposeDrag::Resize)) {
                        c.rewrap_body();
                    }
                    c.drag.take().is_some()
                } else {
                    false
                };
                if was_dragging {
                    self.save_layout_prefs();
                }
            }
            _ => {}
        }
    }

    /// Open the interactive menu bar (Mode::Menu).
    fn open_menu(&mut self) {
        self.menu_state = Some(crate::menu::MenuState::new());
        self.mode = Mode::Menu;
    }

    /// Handle a key while the menu bar is active.
    fn handle_menu_key(&mut self, key: KeyEvent) {
        use crate::menu::MENUS;
        use crossterm::event::KeyCode;
        let mut ms = match self.menu_state {
            Some(s) => s,
            None => {
                self.mode = Mode::Normal;
                return;
            }
        };
        let n = MENUS.len();
        match key.code {
            KeyCode::Esc | KeyCode::F(10) => {
                self.menu_state = None;
                self.mode = Mode::Normal;
                return;
            }
            KeyCode::Left | KeyCode::BackTab => {
                ms.col = (ms.col + n - 1) % n;
                ms.item = 0;
                ms.open = ms.open && !MENUS[ms.col].items.is_empty();
            }
            KeyCode::Right | KeyCode::Tab => {
                ms.col = (ms.col + 1) % n;
                ms.item = 0;
                ms.open = ms.open && !MENUS[ms.col].items.is_empty();
            }
            KeyCode::Down => {
                if ms.open {
                    let len = MENUS[ms.col].items.len().max(1);
                    ms.item = (ms.item + 1) % len;
                } else if !MENUS[ms.col].items.is_empty() {
                    ms.open = true;
                    ms.item = 0;
                }
            }
            KeyCode::Up => {
                if ms.open {
                    if ms.item == 0 {
                        ms.open = false;
                    } else {
                        ms.item -= 1;
                    }
                }
            }
            KeyCode::Enter => {
                let m = &MENUS[ms.col];
                let action = if !m.items.is_empty() {
                    if ms.open {
                        Some(m.items[ms.item].action)
                    } else {
                        ms.open = true;
                        ms.item = 0;
                        None
                    }
                } else {
                    m.action
                };
                if let Some(a) = action {
                    self.menu_state = None;
                    self.mode = Mode::Normal;
                    self.dispatch(a);
                    return;
                }
            }
            _ => {}
        }
        self.menu_state = Some(ms);
    }

    /// Cycle the value of the currently-selected settings field (←/→).
    fn settings_cycle(&mut self, dir: i32) {
        use crate::settings::SettingsField;
        let field = match self.settings_state.as_ref() {
            Some(s) => s.field,
            None => return,
        };
        match field {
            SettingsField::Theme => self.cycle_theme(dir),
            SettingsField::AiProvider => {
                if let Some(state) = self.settings_state.as_mut() {
                    state.draft.ai_provider = if dir >= 0 {
                        state.draft.ai_provider.next()
                    } else {
                        state.draft.ai_provider.prev()
                    };
                }
            }
            _ => {}
        }
    }

    /// Kick off a background AI reply generation for the open compose modal.
    /// Empty body => reply from the thread; non-empty => refine the user's notes
    /// using the thread. Result is inserted at the body cursor when it arrives.
    fn ai_generate_reply(&mut self, instruction: String) {
        if self.ai_generating {
            self.set_status("Already generating...");
            return;
        }
        let compose = match self.compose.as_ref() {
            Some(c) => c,
            None => return,
        };
        let body_text = compose.body.lines().join("\n");
        let (user_notes, quoted) = crate::ai::split_notes_and_quote(&body_text);

        let acc = self.accounts.get(compose.from_idx).map(|a| &a.account);
        let my_name = acc.map(|a| a.display_name.clone()).unwrap_or_default();
        let my_email = acc.map(|a| a.address.email.clone()).unwrap_or_default();
        let subject_fallback = compose.subject.value().to_string();

        // Only treat the reader's selected message as context when this compose
        // is actually a reply/forward. For a brand-new email, the background
        // message must NOT be pulled in as the "original".
        let is_reply = compose.draft.in_reply_to.is_some();
        let msg = if is_reply { self.current_message().cloned() } else { None };
        let body = if is_reply { self.current_body.clone() } else { None };

        let original = if is_reply {
            body.as_ref()
                .map(crate::ai::body_to_text)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| crate::ai::unquote(&quoted))
        } else {
            String::new()
        };

        let (from, subject, date) = match &msg {
            Some(m) => (
                m.headers.from.first().map(|a| a.format()).unwrap_or_default(),
                m.headers.subject.clone(),
                m.headers.date.format("%Y-%m-%d %H:%M").to_string(),
            ),
            None => (String::new(), subject_fallback, String::new()),
        };

        if original.trim().is_empty() && user_notes.trim().is_empty() && instruction.trim().is_empty()
        {
            self.set_status(
                "Nothing to work from - type some notes, add an instruction (Ctrl-T), or reply to a message",
            );
            return;
        }

        let ctx = crate::ai::ReplyContext {
            my_name,
            my_email,
            from,
            subject,
            date,
            original,
            user_notes,
            instruction,
            is_reply,
        };
        let prompt = crate::ai::build_prompt(&ctx);
        let (tx, rx) = std::sync::mpsc::channel();
        self.ai_rx = Some(rx);
        self.ai_generating = true;
        self.set_status(format!(
            "Generating {} with {}...",
            if is_reply { "reply" } else { "email" },
            self.settings.ai_provider.label()
        ));
        crate::ai::spawn_generate(
            self.settings.ai_provider,
            self.settings.ai_model.clone(),
            prompt,
            tx,
        );
    }

    fn file_picker_toggle(&mut self) {
        let s = match self.file_picker.as_mut() { Some(s) => s, None => return };
        let idx = s.selected_idx;
        if let Some(entry) = s.entries.get(idx) {
            if entry.is_dir {
                let new_dir = entry.path.clone();
                s.current_dir = new_dir;
                s.reload();
            } else {
                let path = entry.path.clone();
                if let Some(pos) = s.picked.iter().position(|p| p == &path) {
                    s.picked.remove(pos);
                } else {
                    s.picked.push(path);
                }
            }
        }
    }

    fn file_picker_parent(&mut self) {
        let s = match self.file_picker.as_mut() { Some(s) => s, None => return };
        if let Some(parent) = s.current_dir.parent().map(|p| p.to_path_buf()) {
            s.current_dir = parent;
            s.reload();
        }
    }

    fn file_picker_confirm(&mut self) {
        let picked = match self.file_picker.take() {
            Some(s) => s.picked,
            None => return,
        };
        self.mode = Mode::Compose;
        if let Some(compose) = self.compose.as_mut() {
            compose.draft.attachments.retain(|a| picked.contains(&a.path));
            for path in &picked {
                if compose.draft.attachments.iter().any(|a| &a.path == path) {
                    continue;
                }
                let filename = path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_string();
                let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                let mime_type = mime_for_path(path);
                compose.draft.attachments.push(imt_core::draft::DraftAttachment {
                    filename,
                    mime_type,
                    path: path.clone(),
                    size,
                });
            }
        }
        if picked.is_empty() {
            self.set_status("No attachments selected");
        } else {
            self.set_status(format!("{} attachment(s) added", picked.len()));
        }
    }

    fn cycle_tls(&mut self, delta: i32) {
        let o = match self.onboarding.as_mut() {
            Some(o) => o,
            None => return,
        };
        if o.field == OnboardingField::AuthType {
            o.use_oauth2 = !o.use_oauth2;
            return;
        }
        if o.field == OnboardingField::KeepOnServer {
            o.keep_on_server = !o.keep_on_server;
            return;
        }
        let target = match o.field {
            OnboardingField::ImapTls => &mut o.imap_tls,
            OnboardingField::SmtpTls => &mut o.smtp_tls,
            _ => return,
        };
        let order = [Tls::Implicit, Tls::StartTls, Tls::None];
        let cur = order.iter().position(|t| *t == *target).unwrap_or(0) as i32;
        let next = (cur + delta).rem_euclid(order.len() as i32) as usize;
        *target = order[next];
        match o.field {
            OnboardingField::ImapTls => o.user_edited_imap = true,
            OnboardingField::SmtpTls => o.user_edited_smtp = true,
            _ => {}
        }
    }

    /// Generate the OAuth2 PKCE verifier and auth URL if not already done.
    ///
    /// Delegates to `imt_net::OAuthFlow` so PKCE, state token, and provider
    /// scope/URL handling stay consistent with the rest of the workspace.
    fn ensure_oauth_url_generated(&mut self) {
        let o = match self.onboarding.as_mut() { Some(o) => o, None => return };
        if !o.use_oauth2 || o.oauth_pkce_verifier.is_some() { return; }

        let client_id = o.client_id.value().trim().to_string();
        if client_id.is_empty() { return; }

        let client_secret_raw = o.client_secret.value().trim().to_string();
        let client_secret = if client_secret_raw.is_empty() { None } else { Some(client_secret_raw) };

        // Detect provider from IMAP host; default to Google when unknown.
        let imap_host = o.imap_host.value().to_string();
        let provider = imt_net::OAuthProvider::from_imap_host(&imap_host)
            .unwrap_or(imt_net::OAuthProvider::Google);

        let redirect_uri = o.oauth_redirect_uri.clone();
        let email = o.email.value().trim().to_string();
        let login_hint: Option<&str> = if email.is_empty() { None } else { Some(email.as_str()) };

        let flow = imt_net::OAuthFlow::new(provider, client_id, client_secret);
        let (url, verifier, state) = flow.authorize_url(&redirect_uri, login_hint);
        let url_string = url.to_string();

        o.oauth_pkce_verifier = Some(verifier.0);
        o.oauth_state = Some(state.0);
        o.oauth_auth_url = Some(url_string.clone());

        // Best-effort: open in default browser.
        tokio::spawn(async move {
            let _ = tokio::process::Command::new("xdg-open").arg(&url_string).spawn();
        });
    }

    fn save_onboarding(&mut self) {
        let form = match self.onboarding.as_ref().map(|o| o.to_form()) {
            Some(Ok(f)) => f,
            Some(Err(e)) => {
                self.status = format!("Invalid: {e}");
                self.last_error = Some(e.to_string());
                return;
            }
            None => return,
        };
        if let Some(edit_id) = self.onboarding_edit_id.take() {
            let pw_changed = !form.password.is_empty();
            match self.data.update_account(edit_id, form, pw_changed) {
                Ok(()) => {
                    self.onboarding = None;
                    self.mode = Mode::Normal;
                    self.set_status("Account updated");
                }
                Err(e) => {
                    self.set_status(format!("Update failed: {e}"));
                    self.last_error = Some(e.to_string());
                }
            }
            return;
        }
        match self.data.add_account(form) {
            Ok(id) => {
                let accounts_raw = self.data.accounts();
                self.accounts = accounts_raw
                    .into_iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let folders = self.data.folders(a.id);
                        AccountView { account: a, folders, expanded: i == 0 }
                    })
                    .collect();
                if let Some(idx) = self.accounts.iter().position(|a| a.account.id == id) {
                    self.sidebar_account_idx = idx;
                    self.sidebar_folder_idx = 0;
                    if let Some(av) = self.accounts.get_mut(idx) {
                        av.expanded = true;
                    }
                }
                self.open_selected_folder();
                self.onboarding = None;
                self.mode = Mode::Normal;
                self.status = "Account added".into();
            }
            Err(e) => {
                self.status = format!("Add failed: {e}");
                self.last_error = Some(e.to_string());
            }
        }
    }

    fn save_settings(&mut self) {
        let Some(state) = self.settings_state.as_ref() else { return; };
        let mut new_settings = state.draft.clone();
        new_settings.auto_refresh_secs = state
            .auto_refresh_secs
            .value()
            .parse::<u32>()
            .unwrap_or(self.settings.auto_refresh_secs);
        new_settings.browser = state.browser.value().to_string();
        new_settings.ai_model = state.ai_model.value().trim().to_string();
        if let Some(cb) = self.on_settings_changed.clone() {
            cb(&new_settings);
        }
        self.apply_settings(new_settings);
        self.settings_state = None;
        self.mode = Mode::Normal;
        self.set_status("Settings saved");
    }

    fn toggle_setting_field(&mut self) {
        use crate::settings::SettingsField;
        let Some(state) = self.settings_state.as_mut() else { return; };
        match state.field {
            SettingsField::MarkReadOnOpen => state.draft.mark_read_on_open = !state.draft.mark_read_on_open,
            SettingsField::HtmlExternal => state.draft.html_external = !state.draft.html_external,
            SettingsField::ShowSnippet => state.draft.show_snippet = !state.draft.show_snippet,
            SettingsField::Theme => self.cycle_theme(1),
            _ => {}
        }
    }

    fn cycle_theme(&mut self, dir: i32) {
        let Some(state) = self.settings_state.as_mut() else { return; };
        state.draft.theme = if dir >= 0 {
            state.draft.theme.next()
        } else {
            state.draft.theme.prev()
        };
        crate::theme::apply(state.draft.theme);
    }

    /// Whether a message has any attachments. Uses the persisted/synced
    /// `has_attachments` flag (set from the Content-Type at envelope time and
    /// corrected once the body is fetched) and the loaded body if present. Does
    /// not trigger a body fetch, so it is cheap to call per list row.
    pub fn message_has_attachments(&self, m: &Message) -> bool {
        m.has_attachments
            || m.body
                .as_ref()
                .map(|b| !b.attachments.is_empty())
                .unwrap_or(false)
    }

    fn open_attachment_viewer(&mut self) {
        if self.mode != Mode::Thread {
            self.flush_pending_preview();
        }
        // In the conversation view, view the selected thread message's
        // attachments; otherwise the message open in the reader.
        let (attachments, return_mode) = if self.mode == Mode::Thread {
            let body = self.thread_state.as_ref().and_then(|ts| {
                ts.messages
                    .get(ts.selected)
                    .and_then(|m| {
                        self.data
                            .message_body(m.id)
                            .or_else(|| m.body.clone())
                    })
            });
            match body {
                Some(b) if !b.attachments.is_empty() => (b.attachments, Mode::Thread),
                Some(_) => { self.set_status("No attachments on this message"); return; }
                None => { self.set_status("Message not downloaded yet"); return; }
            }
        } else {
            match self.current_body.as_ref() {
                Some(b) if !b.attachments.is_empty() => (b.attachments.clone(), Mode::Normal),
                Some(_) => { self.set_status("No attachments"); return; }
                None => { self.set_status("Open a message first"); return; }
            }
        };
        self.attachment_viewer = Some(AttachmentViewerState {
            attachments,
            mode: AttachmentViewMode::Listing { selected: 0 },
            save_dest: None,
            return_mode,
        });
        self.mode = Mode::AttachmentViewer;
    }

    fn attachment_view_open(&mut self) {
        let av = match self.attachment_viewer.as_mut() { Some(s) => s, None => return };
        let idx = match &av.mode {
            AttachmentViewMode::Listing { selected } => *selected,
            // Pressing Enter while viewing returns to the listing.
            _ => { av.mode = AttachmentViewMode::Listing { selected: 0 }; return; }
        };
        let att = match av.attachments.get(idx) { Some(a) => a.clone(), None => return };
        let path = match &att.temp_path {
            Some(p) => p.clone(),
            None => {
                self.set_status("Attachment data not available - reopen the message to download it");
                return;
            }
        };
        let kind = crate::attachments::classify(&att.mime_type, &att.filename);
        match kind {
            crate::attachments::AttachmentKind::Image => {
                match crate::attachments::load_image(&path) {
                    Ok(img) => {
                        if let Some(av) = self.attachment_viewer.as_mut() {
                            av.mode = AttachmentViewMode::ViewingImage { idx, image: std::sync::Arc::new(img) };
                        }
                    }
                    Err(e) => self.set_status(format!("Image: {e}")),
                }
            }
            crate::attachments::AttachmentKind::Pdf
            | crate::attachments::AttachmentKind::Docx
            | crate::attachments::AttachmentKind::Text => {
                self.set_status("Extracting...");
                let content = crate::attachments::extract_text(&path, kind)
                    .unwrap_or_else(|e| format!("[{e}]"));
                if let Some(av) = self.attachment_viewer.as_mut() {
                    av.mode = AttachmentViewMode::Viewing { idx, content, scroll: 0 };
                }
                self.clear_status();
            }
            crate::attachments::AttachmentKind::Other => {
                let content = format!(
                    "[Binary file: {}]\nMIME type: {}\nSize: {} bytes\n\nPress [s] to save to Downloads.",
                    att.filename, att.mime_type, att.size
                );
                if let Some(av) = self.attachment_viewer.as_mut() {
                    av.mode = AttachmentViewMode::Viewing { idx, content, scroll: 0 };
                }
            }
        }
    }

    fn attachment_close(&mut self) {
        match self.attachment_viewer.as_ref().map(|av| &av.mode) {
            Some(AttachmentViewMode::Viewing { .. }) | Some(AttachmentViewMode::ViewingImage { .. }) => {
                if let Some(av) = self.attachment_viewer.as_mut() {
                    av.mode = AttachmentViewMode::Listing { selected: 0 };
                }
            }
            _ => {
                let return_mode = self
                    .attachment_viewer
                    .as_ref()
                    .map(|av| av.return_mode)
                    .unwrap_or(Mode::Normal);
                self.attachment_viewer = None;
                self.mode = return_mode;
            }
        }
    }

    fn attachment_save(&mut self) {
        let av = match self.attachment_viewer.as_ref() { Some(s) => s, None => return };
        let idx = match &av.mode {
            AttachmentViewMode::Listing { selected } => *selected,
            AttachmentViewMode::Viewing { idx, .. } => *idx,
            AttachmentViewMode::ViewingImage { idx, .. } => *idx,
        };
        let att = match av.attachments.get(idx) { Some(a) => a.clone(), None => return };
        let src = match &att.temp_path {
            Some(p) => p.clone(),
            None => { self.set_status("Attachment data not available"); return; }
        };
        let downloads = directories::UserDirs::new()
            .and_then(|u| u.download_dir().map(|p| p.to_path_buf()))
            .or_else(|| directories::UserDirs::new().map(|u| u.home_dir().join("Downloads")))
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let dest = downloads.join(&att.filename);
        match std::fs::copy(&src, &dest) {
            Ok(_) => self.set_status(format!("Saved to {}", dest.display())),
            Err(e) => self.set_status(format!("Save failed: {}", e)),
        }
    }

    fn edit_selected_account(&mut self) {
        let Some(state) = self.accounts_state.as_ref() else { return; };
        let Some(av) = self.accounts.get(state.selected) else { return; };
        let acc = &av.account;
        let mut form = OnboardingState::new();
        form.display_name = tui_input::Input::new(acc.display_name.clone());
        form.email = tui_input::Input::new(acc.address.email.clone());
        form.imap_host = tui_input::Input::new(acc.imap.host.clone());
        form.imap_port = tui_input::Input::new(acc.imap.port.to_string());
        form.imap_tls = acc.imap.tls;
        form.smtp_host = tui_input::Input::new(acc.smtp.host.clone());
        form.smtp_port = tui_input::Input::new(acc.smtp.port.to_string());
        form.smtp_tls = acc.smtp.tls;
        let user = match &acc.imap.auth {
            imt_core::AuthMethod::Password { username } => username.clone(),
            imt_core::AuthMethod::OAuth2 { username, .. } => username.clone(),
        };
        form.username = tui_input::Input::new(user);
        form.keep_on_server = acc.keep_on_server;
        form.user_edited_imap = true;
        form.user_edited_smtp = true;
        self.onboarding_edit_id = Some(acc.id);
        self.onboarding = Some(form);
        self.accounts_state = None;
        self.mode = Mode::Onboarding;
    }

    fn delete_selected_account(&mut self) {
        let pending_id = self.accounts_state.as_ref().and_then(|s| s.confirm_delete);
        if let Some(id) = pending_id {
            let result = self.data.delete_account(id);
            if let Some(s) = self.accounts_state.as_mut() {
                s.confirm_delete = None;
            }
            match result {
                Ok(()) => self.set_status("Account deleted"),
                Err(e) => self.set_status(format!("Delete failed: {e}")),
            }
            return;
        }
        let target_id = self
            .accounts_state
            .as_ref()
            .and_then(|s| self.accounts.get(s.selected).map(|av| av.account.id));
        if let (Some(id), Some(s)) = (target_id, self.accounts_state.as_mut()) {
            s.confirm_delete = Some(id);
        }
    }

    fn open_html_viewer(&mut self) {
        self.flush_pending_preview();
        let html = match self.current_body.as_ref().and_then(|b| b.text_html.clone()) {
            Some(h) => h,
            None => {
                self.set_status("No HTML body in this message");
                return;
            }
        };
        let content = match html2text::from_read(html.as_bytes(), 120) {
            Ok(rendered) => rendered,
            Err(_) => html,
        };
        self.html_viewer = Some((content, 0));
        self.mode = Mode::HtmlViewer;
    }

    fn focus_next(&mut self) {
        if self.mode == Mode::Compose {
            if let Some(c) = self.compose.as_mut() {
                c.field = c.field.next();
            }
            return;
        }
        if self.mode == Mode::Onboarding {
            if let Some(o) = self.onboarding.as_mut() {
                let oauth2 = o.use_oauth2;
                // Generate auth URL when the user first reaches AuthCode.
                let next = o.field.next(oauth2);
                if next == OnboardingField::AuthCode {
                    self.ensure_oauth_url_generated();
                }
                if let Some(o) = self.onboarding.as_mut() { o.field = next; }
            }
            return;
        }
        if self.mode == Mode::Settings {
            if let Some(s) = self.settings_state.as_mut() {
                s.field = s.field.next();
            }
            return;
        }
        self.focus = match self.focus {
            Focus::Sidebar => {
                if !self.sidebar_on_account {
                    self.open_selected_folder();
                }
                Focus::MessageList
            }
            Focus::MessageList => Focus::Reader,
            Focus::Reader => Focus::Sidebar,
        };
        self.reschedule_body_fetch();
    }

    fn focus_prev(&mut self) {
        if self.mode == Mode::Compose {
            if let Some(c) = self.compose.as_mut() {
                c.field = c.field.prev();
            }
            return;
        }
        if self.mode == Mode::Onboarding {
            if let Some(o) = self.onboarding.as_mut() {
                let oauth2 = o.use_oauth2;
                o.field = o.field.prev(oauth2);
            }
            return;
        }
        if self.mode == Mode::Settings {
            if let Some(s) = self.settings_state.as_mut() {
                s.field = s.field.prev();
            }
            return;
        }
        self.focus = match self.focus {
            Focus::Sidebar => Focus::Reader,
            Focus::MessageList => Focus::Sidebar,
            Focus::Reader => Focus::MessageList,
        };
        self.reschedule_body_fetch();
    }

    /// ← : collapse / parent account in sidebar, else previous pane.
    fn pane_left(&mut self) {
        match self.focus {
            Focus::Sidebar => {
                if !self.sidebar_on_account {
                    self.sidebar_on_account = true;
                    self.refresh_messages();
                    return;
                }
                let collapsed = self
                    .accounts
                    .get_mut(self.sidebar_account_idx)
                    .is_some_and(|av| {
                        if av.expanded {
                            av.expanded = false;
                            true
                        } else {
                            false
                        }
                    });
                if collapsed {
                    self.clamp_sidebar_offset();
                }
            }
            Focus::MessageList => {
                self.focus = Focus::Sidebar;
                self.reschedule_body_fetch();
            }
            Focus::Reader => {
                self.focus = Focus::MessageList;
                self.reschedule_body_fetch();
            }
        }
    }

    /// → : expand collapsed account in sidebar, else next pane.
    fn pane_right(&mut self) {
        match self.focus {
            Focus::Sidebar => {
                if self.sidebar_on_account {
                    if let Some(av) = self.accounts.get_mut(self.sidebar_account_idx) {
                        if !av.expanded {
                            av.expanded = true;
                            return;
                        }
                    }
                }
                if !self.sidebar_on_account {
                    self.open_selected_folder();
                }
                self.focus = Focus::MessageList;
                self.reschedule_body_fetch();
            }
            Focus::MessageList => {
                self.focus = Focus::Reader;
                self.flush_pending_preview();
                self.reschedule_body_fetch();
            }
            Focus::Reader => {}
        }
    }

    fn move_up(&mut self) {
        if self.mode == Mode::Search {
            if self.message_idx > 0 {
                self.message_idx -= 1;
                self.schedule_preview();
            }
            return;
        }
        if self.mode == Mode::Thread {
            if let Some(t) = self.thread_state.as_mut() {
                if t.selected > 0 {
                    t.selected -= 1;
                    t.scroll = 0;
                    self.reschedule_body_fetch();
                }
            }
            return;
        }
        if self.mode == Mode::HtmlViewer {
            if let Some((_, scroll)) = self.html_viewer.as_mut() {
                *scroll = scroll.saturating_sub(1);
            }
            return;
        }
        if self.mode == Mode::AttachmentViewer {
            if let Some(av) = self.attachment_viewer.as_mut() {
                match &mut av.mode {
                    AttachmentViewMode::Listing { selected } => { if *selected > 0 { *selected -= 1; } }
                    AttachmentViewMode::Viewing { scroll, .. } => { *scroll = scroll.saturating_sub(1); }
                    AttachmentViewMode::ViewingImage { .. } => {}
                }
            }
            return;
        }
        if self.mode == Mode::FilePicker {
            if let Some(s) = self.file_picker.as_mut() {
                if s.selected_idx > 0 { s.selected_idx -= 1; }
            }
            return;
        }
        if self.mode == Mode::Move {
            if let Some(s) = self.move_state.as_mut() {
                if s.selected > 0 { s.selected -= 1; }
            }
            return;
        }
        if self.mode == Mode::Accounts {
            if let Some(s) = self.accounts_state.as_mut() {
                if s.selected > 0 { s.selected -= 1; }
                s.confirm_delete = None;
            }
            return;
        }
        match self.focus {
            Focus::Sidebar => self.sidebar_up(),
            Focus::MessageList => {
                if self.message_idx > 0 {
                    self.message_idx -= 1;
                    self.schedule_preview();
                }
            }
            Focus::Reader => {
                self.reader_scroll = self.reader_scroll.saturating_sub(1);
            }
        }
    }

    fn move_down(&mut self) {
        if self.mode == Mode::Search {
            if self.message_idx + 1 < self.messages.len() {
                self.message_idx += 1;
                self.schedule_preview();
            }
            if self.more_search_hits {
                self.maybe_load_more_messages();
            }
            return;
        }
        if self.mode == Mode::Thread {
            if let Some(t) = self.thread_state.as_mut() {
                if t.selected + 1 < t.messages.len() {
                    t.selected += 1;
                    t.scroll = 0;
                    self.reschedule_body_fetch();
                }
            }
            return;
        }
        if self.mode == Mode::HtmlViewer {
            if let Some((_, scroll)) = self.html_viewer.as_mut() {
                *scroll = scroll.saturating_add(1);
            }
            return;
        }
        if self.mode == Mode::AttachmentViewer {
            if let Some(av) = self.attachment_viewer.as_mut() {
                match &mut av.mode {
                    AttachmentViewMode::Listing { selected } => {
                        if *selected + 1 < av.attachments.len() { *selected += 1; }
                    }
                    AttachmentViewMode::Viewing { scroll, .. } => { *scroll = scroll.saturating_add(1); }
                    AttachmentViewMode::ViewingImage { .. } => {}
                }
            }
            return;
        }
        if self.mode == Mode::FilePicker {
            if let Some(s) = self.file_picker.as_mut() {
                if s.selected_idx + 1 < s.entries.len() { s.selected_idx += 1; }
            }
            return;
        }
        if self.mode == Mode::Move {
            if let Some(s) = self.move_state.as_mut() {
                if s.selected + 1 < s.folders.len() { s.selected += 1; }
            }
            return;
        }
        if self.mode == Mode::Accounts {
            if let Some(s) = self.accounts_state.as_mut() {
                if s.selected + 1 < self.accounts.len() { s.selected += 1; }
                s.confirm_delete = None;
            }
            return;
        }
        match self.focus {
            Focus::Sidebar => self.sidebar_down(),
            Focus::MessageList => {
                if self.message_idx + 1 < self.messages.len() {
                    self.message_idx += 1;
                    self.schedule_preview();
                }
                self.maybe_load_more_messages();
            }
            Focus::Reader => {
                self.reader_scroll = self.reader_scroll.saturating_add(1);
            }
        }
    }

    fn sidebar_up(&mut self) {
        if self.sidebar_on_account {
            if self.sidebar_account_idx == 0 {
                return;
            }
            self.sidebar_account_idx -= 1;
            let prev = &self.accounts[self.sidebar_account_idx];
            if prev.expanded && !prev.folders.is_empty() {
                self.sidebar_on_account = false;
                self.sidebar_folder_idx = prev.folders.len() - 1;
                self.schedule_open_selected_folder();
            } else {
                // Previous account header: debounce combined corpus load while skimming.
                self.sidebar_folder_idx = 0;
                self.schedule_open_selected_folder();
            }
            return;
        }
        if self.sidebar_folder_idx > 0 {
            self.sidebar_folder_idx -= 1;
            self.schedule_open_selected_folder();
        } else {
            self.sidebar_on_account = true;
            self.schedule_open_selected_folder();
        }
    }

    fn sidebar_down(&mut self) {
        if self.sidebar_on_account {
            let expanded = self
                .accounts
                .get(self.sidebar_account_idx)
                .map(|a| a.expanded)
                .unwrap_or(false);
            let folders_len = self
                .accounts
                .get(self.sidebar_account_idx)
                .map(|a| a.folders.len())
                .unwrap_or(0);
            if expanded && folders_len > 0 {
                self.sidebar_on_account = false;
                self.sidebar_folder_idx = 0;
                self.schedule_open_selected_folder();
            } else if self.sidebar_account_idx + 1 < self.accounts.len() {
                self.sidebar_account_idx += 1;
                self.sidebar_on_account = true;
                self.sidebar_folder_idx = 0;
                self.schedule_open_selected_folder();
            }
            return;
        }
        let folders_len = self
            .accounts
            .get(self.sidebar_account_idx)
            .map(|a| a.folders.len())
            .unwrap_or(0);
        if self.sidebar_folder_idx + 1 < folders_len {
            self.sidebar_folder_idx += 1;
            self.schedule_open_selected_folder();
        } else if self.sidebar_account_idx + 1 < self.accounts.len() {
            self.sidebar_account_idx += 1;
            self.sidebar_on_account = true;
            self.sidebar_folder_idx = 0;
            self.schedule_open_selected_folder();
        }
    }

    fn page(&mut self, delta: i32) {
        if self.mode == Mode::Search {
            let new = (self.message_idx as i32 + delta)
                .clamp(0, self.messages.len().saturating_sub(1) as i32) as usize;
            if new != self.message_idx {
                self.message_idx = new;
                self.schedule_preview();
            }
            if delta > 0 && self.more_search_hits {
                self.maybe_load_more_messages();
            }
            return;
        }
        if self.mode == Mode::Thread {
            if let Some(t) = self.thread_state.as_mut() {
                if delta < 0 {
                    t.scroll = t.scroll.saturating_sub((-delta) as u16);
                } else {
                    t.scroll = t.scroll.saturating_add(delta as u16);
                }
            }
            return;
        }
        match self.focus {
            Focus::MessageList => {
                let new = (self.message_idx as i32 + delta).clamp(0, self.messages.len().saturating_sub(1) as i32) as usize;
                if new != self.message_idx {
                    self.message_idx = new;
                    self.schedule_preview();
                }
                if delta > 0 {
                    self.maybe_load_more_messages();
                }
            }
            Focus::Reader => {
                if delta < 0 {
                    self.reader_scroll = self.reader_scroll.saturating_sub((-delta) as u16);
                } else {
                    self.reader_scroll = self.reader_scroll.saturating_add(delta as u16);
                }
            }
            Focus::Sidebar => {
                for _ in 0..delta.unsigned_abs() {
                    if delta > 0 { self.sidebar_down(); } else { self.sidebar_up(); }
                }
            }
        }
    }

    fn goto(&mut self, idx: usize) {
        if self.focus == Focus::MessageList {
            self.message_idx = idx.min(self.messages.len().saturating_sub(1));
            self.refresh_body();
            self.maybe_load_more_messages();
        }
    }

    /// When the cursor reaches the last loaded message and the folder has more
    /// messages than currently loaded, ask the data source for the next page.
    fn maybe_load_more_messages(&mut self) {
        if self.messages.is_empty() || self.message_idx + 1 < self.messages.len() {
            return;
        }
        if self.more_search_hits {
            let hits = self.search_page(self.messages.len() as u32, SEARCH_PAGE_SIZE);
            self.search_limit += SEARCH_PAGE_SIZE;
            for hit in hits {
                if self.search_results.insert(hit.id) {
                    self.messages.push(hit);
                }
            }
            return;
        }
        if self.sidebar_on_account || self.message_filter_active() {
            return;
        }
        if let Some(folder) = self.current_folder() {
            if (folder.message_count as usize) > self.all_messages.len() {
                self.data.load_more_messages(folder.id);
            }
        }
    }

    fn cycle_account(&mut self, delta: i32) {
        let n = self.accounts.len();
        if n == 0 { return; }
        let new = ((self.sidebar_account_idx as i32 + delta).rem_euclid(n as i32)) as usize;
        self.sidebar_account_idx = new;
        self.sidebar_folder_idx = 0;
        self.schedule_open_selected_folder();
    }

    fn open_message(&mut self) {
        if self.mode == Mode::Search {
            // Keep the filtered list; leave search editing mode.
            self.mode = Mode::Normal;
            if self.current_message().is_some() {
                self.focus = Focus::MessageList;
                self.refresh_body();
            }
            return;
        }
        if self.focus == Focus::Sidebar {
            if self.sidebar_on_account {
                self.toggle_account_expanded();
            } else {
                self.open_selected_folder();
                self.focus = Focus::MessageList;
            }
            return;
        }
        if let Some(m) = self.current_message() {
            let folder_id = m.folder_id;
            let msg_id = m.id;
            // Account-wide (or cross-folder) hits: land the sidebar on the message's folder.
            if self.sidebar_on_account
                || self.current_folder().map(|f| f.id) != Some(folder_id)
            {
                self.select_sidebar_folder(folder_id);
                self.refresh_messages();
                if let Some(idx) = self.messages.iter().position(|m| m.id == msg_id) {
                    self.message_idx = idx;
                }
            }
            self.focus = Focus::Reader;
            self.refresh_body();
            self.request_current_body_now();
        }
    }

    /// Point the sidebar at `folder_id` within the current account (clears account-header cursor).
    fn select_sidebar_folder(&mut self, folder_id: FolderId) {
        let Some(acc) = self.accounts.get(self.sidebar_account_idx) else {
            return;
        };
        let Some(idx) = acc.folders.iter().position(|f| f.id == folder_id) else {
            return;
        };
        self.sidebar_on_account = false;
        self.sidebar_folder_idx = idx;
        self.clamp_sidebar_offset();
    }

    fn toggle_account_expanded(&mut self) {
        if let Some(av) = self.accounts.get_mut(self.sidebar_account_idx) {
            av.expanded = !av.expanded;
        }
        self.clamp_sidebar_offset();
    }

    fn back_to_list(&mut self) {
        if self.mode == Mode::Search {
            self.clear_message_filter();
            self.mode = Mode::Normal;
            self.clear_status();
            return;
        }
        // Reader: Esc returns to the list first (filter stays until another Esc).
        if self.focus == Focus::Reader {
            self.focus = Focus::MessageList;
            return;
        }
        // Message list (or sidebar) with a kept filter: Esc clears it.
        if self.message_filter_active() {
            self.clear_message_filter();
            self.clear_status();
        }
    }

    fn delete_current(&mut self) {
        let id = match self.current_message() {
            Some(m) => m.id,
            None => return,
        };
        match self.data.delete_message(id) {
            Ok(()) => {
                self.set_status("Moved to Trash");
                self.refresh_messages();
            }
            Err(e) => self.set_status(format!("Delete failed: {e}")),
        }
    }

    fn mark_as_spam_current(&mut self) {
        let id = match self.current_message() {
            Some(m) => m.id,
            None => return,
        };
        match self.data.mark_as_spam(id) {
            Ok(()) => {
                self.set_status("Marked as spam → Junk");
                self.refresh_messages();
            }
            Err(e) => self.set_status(format!("Mark as spam failed: {e}")),
        }
    }

    fn empty_trash_current(&mut self) {
        let folder = match self.current_folder() {
            Some(f) => f.clone(),
            None => return,
        };
        if folder.role != imt_core::FolderRole::Trash {
            self.set_status("Empty Trash only works inside the Trash folder");
            return;
        }
        match self.data.empty_trash(folder.id) {
            Ok(()) => {
                self.set_status("Emptying Trash...");
                self.refresh_messages();
            }
            Err(e) => self.set_status(format!("Empty Trash failed: {e}")),
        }
    }

    fn toggle_read_current(&mut self) {
        let m = match self.current_message() {
            Some(m) => m,
            None => return,
        };
        let id = m.id;
        let now_seen = !m.is_unread();
        self.data.set_seen(id, !now_seen);
        self.refresh_messages();
        self.set_status(if now_seen { "Marked unread" } else { "Marked read" });
    }

    fn open_move_modal(&mut self) {
        let id = match self.current_message() {
            Some(m) => m.id,
            None => return,
        };
        let acc = match self.current_account() {
            Some(a) => a.id,
            None => return,
        };
        let current_folder = self.current_folder().map(|f| f.id);
        let folders: Vec<_> = self
            .data
            .folders(acc)
            .into_iter()
            .filter(|f| Some(f.id) != current_folder)
            .collect();
        if folders.is_empty() {
            self.set_status("No other folders");
            return;
        }
        self.move_state = Some(MoveState { message_id: id, folders, selected: 0 });
        self.mode = Mode::Move;
    }

    fn move_select(&mut self) {
        let dest = match self.move_state.as_ref() {
            Some(s) => s.folders.get(s.selected).map(|f| (s.message_id, f.id)),
            None => None,
        };
        if let Some((mid, fid)) = dest {
            match self.data.move_message(mid, fid) {
                Ok(()) => {
                    self.set_status("Moved");
                    self.refresh_messages();
                }
                Err(e) => self.set_status(format!("Move failed: {e}")),
            }
        }
        self.move_state = None;
        self.mode = Mode::Normal;
    }

    fn toggle_flag(&mut self) {
        if let Some(m) = self.current_message() {
            let id = m.id;
            let was_flagged = m.is_flagged();
            self.data.set_flagged(id, !was_flagged);
            if self.message_filter_active() {
                let flags = &mut self.messages[self.message_idx].flags;
                flags.retain(|f| *f != imt_core::Flag::Flagged);
                if !was_flagged {
                    flags.push(imt_core::Flag::Flagged);
                }
            } else {
                self.refresh_messages();
            }
            self.set_status(if was_flagged { "Unmarked as important" } else { "★ Marked as important" });
        }
    }

    fn mark_read(&mut self) {
        if let Some(m) = self.current_message() {
            let id = m.id;
            self.data.mark_read(id);
            self.refresh_messages();
        }
    }

    fn start_compose_new(&mut self) {
        let acc = match self.current_account() {
            Some(a) => a.clone(),
            None => {
                self.open_onboarding();
                return;
            }
        };
        let draft = empty_draft(acc.id, acc.address.clone());
        let accounts: Vec<Account> = self.accounts.iter().map(|a| a.account.clone()).collect();
        let state = ComposeState::from_draft(draft, &accounts);
        self.install_compose(state);
    }

    fn start_reply(&mut self, all: bool) {
        self.flush_pending_preview();
        let acc = match self.current_account() {
            Some(a) => a.clone(),
            None => {
                self.open_onboarding();
                return;
            }
        };
        let msg = match self.current_message() {
            Some(m) => m.clone(),
            None => return,
        };
        let mut msg_with_body = msg.clone();
        msg_with_body.body = self.current_body.clone().or(msg.body.clone());
        let draft = build_reply(&msg_with_body, all, &acc.address);
        let accounts: Vec<Account> = self.accounts.iter().map(|a| a.account.clone()).collect();
        let state = ComposeState::from_draft(draft, &accounts);
        self.install_compose(state);
    }

    fn start_forward(&mut self) {
        self.flush_pending_preview();
        let acc = match self.current_account() {
            Some(a) => a.clone(),
            None => {
                self.open_onboarding();
                return;
            }
        };
        let msg = match self.current_message() {
            Some(m) => m.clone(),
            None => return,
        };
        let mut msg_with_body = msg.clone();
        msg_with_body.body = self.current_body.clone().or(msg.body.clone());
        let draft = build_forward(&msg_with_body, &acc.address);
        let accounts: Vec<Account> = self.accounts.iter().map(|a| a.account.clone()).collect();
        let state = ComposeState::from_draft(draft, &accounts);
        self.install_compose(state);
    }

    fn send_compose(&mut self) {
        let accounts: Vec<Account> = self.accounts.iter().map(|a| a.account.clone()).collect();
        let mut taken = match self.compose.take() {
            Some(c) => c,
            None => return,
        };
        taken.rewrap_body();
        taken.sync_to_draft(&accounts);
        match self.data.send(&taken.draft) {
            Ok(()) => {
                self.sync_backend_status();
                self.status = "Sent".into();
                self.mode = Mode::Normal;
            }
            Err(e) => {
                self.last_error = Some(e.to_string());
                self.status = format!("Send failed: {e}");
                self.compose = Some(taken);
            }
        }
    }

    fn save_compose_draft(&mut self) {
        let accounts: Vec<Account> = self.accounts.iter().map(|a| a.account.clone()).collect();
        if let Some(c) = self.compose.as_mut() {
            c.sync_to_draft(&accounts);
            match self.data.save_draft(&c.draft) {
                Ok(()) => {
                    self.sync_backend_status();
                    self.status = "Draft saved".into();
                }
                Err(e) => self.status = format!("Save failed: {e}"),
            }
        }
    }

    /// Convenience: account ids in display order.
    #[allow(dead_code)]
    pub fn account_ids(&self) -> Vec<AccountId> {
        self.accounts.iter().map(|a| a.account.id).collect()
    }

    /// Convenience: folder ids for a given account.
    #[allow(dead_code)]
    pub fn folder_ids(&self, account: AccountId) -> Vec<FolderId> {
        self.accounts
            .iter()
            .find(|a| a.account.id == account)
            .map(|a| a.folders.iter().map(|f| f.id).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod mouse_tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use ratatui::layout::Rect;
    use std::sync::Arc;

    fn app() -> App {
        App::new(Arc::new(InMemoryDataSource::sample()))
    }

    #[test]
    fn menu_hit_maps_columns_to_menus() {
        let mut a = app();
        a.ui_menu = Rect { x: 0, y: 0, width: 60, height: 1 };
        // "Account" (with caret) spans cols 0..11.
        assert_eq!(a.menu_hit(0), Some(0));
        assert_eq!(a.menu_hit(10), Some(0));
        // "Settings" begins right after.
        assert_eq!(a.menu_hit(11), Some(1));
        // Far past the last label hits nothing.
        assert_eq!(a.menu_hit(200), None);
    }

    #[test]
    fn sidebar_rows_map_to_account_then_folders() {
        let mut a = app();
        a.ui_sidebar = Rect { x: 0, y: 0, width: 24, height: 20 };
        let folder_n = a.accounts[0].folders.len();
        // Account 0 is expanded by default; row y+1 is its header.
        assert!(matches!(a.sidebar_target_at(1), Some(SidebarTarget::Account(0))));
        assert!(matches!(a.sidebar_target_at(2), Some(SidebarTarget::Folder(0, 0))));
        assert_eq!(
            a.sidebar_target_at(1 + folder_n as u16),
            Some(SidebarTarget::Folder(0, folder_n - 1))
        );
        // After account 0's folders comes account 1's header.
        assert_eq!(
            a.sidebar_target_at(2 + folder_n as u16),
            Some(SidebarTarget::Account(1))
        );
        // Above the inner area there is nothing.
        assert!(a.sidebar_target_at(0).is_none());
    }

    #[test]
    fn scrolled_sidebar_first_visible_row_maps_to_offset_target() {
        // Given: sidebar with sidebar_offset past 0
        let mut a = app();
        a.ui_sidebar = Rect { x: 0, y: 0, width: 24, height: 20 };
        // Flat rows: Acc0, F0.., Acc1, ... — offset 3 → first visible is Folder(0, 2)
        a.sidebar_offset = 3;

        // When: sidebar_target_at is asked for the first inner row
        let hit = a.sidebar_target_at(1);

        // Then: it returns the target at that offset (not always Account(0))
        assert!(matches!(hit, Some(SidebarTarget::Folder(0, 2))));
    }

    #[test]
    fn scrolled_sidebar_border_row_still_maps_to_nothing() {
        // Given: sidebar with a non-zero scroll offset
        let mut a = app();
        a.ui_sidebar = Rect { x: 0, y: 0, width: 24, height: 20 };
        a.sidebar_offset = 3;

        // When: sidebar_target_at is asked for the top border row
        let hit = a.sidebar_target_at(0);

        // Then: it returns None
        assert!(hit.is_none());
    }

    #[test]
    fn sidebar_bottom_border_does_not_map_to_a_row() {
        // Given: short sidebar with more rows than fit in the inner area
        let mut a = app();
        // height 5 → top border 0, inner 1..=3, bottom border 4
        a.ui_sidebar = Rect { x: 0, y: 0, width: 24, height: 5 };
        a.sidebar_offset = 0;

        // When: hit-testing the bottom border
        let hit = a.sidebar_target_at(4);

        // Then: nothing (must not map to Folder(0, 2))
        assert!(hit.is_none());
    }

    #[test]
    fn list_bottom_border_does_not_map_to_a_message() {
        // Given: short list pane with show_snippet off
        let mut a = app();
        a.settings.show_snippet = false;
        a.ui_list = Rect { x: 0, y: 0, width: 40, height: 5 };
        a.list_offset = 0;
        assert!(a.messages.len() > 3, "sample inbox needs enough rows");

        // When: hit-testing the bottom border
        let hit = a.message_at_row(4);

        // Then: nothing
        assert_eq!(hit, None);
    }

    #[test]
    fn collapsing_account_clamps_sidebar_offset() {
        // Given: expanded account 0 and an offset past the collapsed row count
        let mut a = app();
        assert!(a.accounts[0].expanded);
        a.sidebar_account_idx = 0;
        a.sidebar_on_account = true;
        a.sidebar_offset = 20;

        // When: the account is collapsed
        a.toggle_account_expanded();

        // Then: offset fits the remaining flat rows (two account headers)
        assert!(!a.accounts[0].expanded);
        assert!(a.sidebar_offset < a.sidebar_visible_row_count());
        assert!(a.sidebar_offset <= 1);
    }

    #[test]
    fn list_rows_map_to_messages() {
        let mut a = app();
        a.settings.show_snippet = false;
        a.ui_list = Rect { x: 0, y: 0, width: 40, height: 20 };
        if a.messages.is_empty() {
            return; // sample seed always has inbox messages, but be defensive
        }
        // First inner row (y+1) is message 0.
        assert_eq!(a.message_at_row(1), Some(0));
        assert_eq!(a.message_at_row(2), Some(1));
        // The top border row is not a message.
        assert_eq!(a.message_at_row(0), None);
    }

    #[test]
    fn scrolled_list_first_visible_row_maps_to_offset_message() {
        // Given: list pane with show_snippet off and list scroll offset past 0
        let mut a = app();
        a.settings.show_snippet = false;
        a.ui_list = Rect { x: 0, y: 0, width: 40, height: 20 };
        assert!(a.messages.len() > 3, "sample inbox needs enough rows");
        a.list_offset = 3;

        // When: message_at_row is asked for the first inner row
        let hit = a.message_at_row(1);

        // Then: it returns the message index at that offset (not always 0)
        assert_eq!(hit, Some(3));
    }

    #[test]
    fn scrolled_list_border_row_still_maps_to_nothing() {
        // Given: list pane with a non-zero scroll offset
        let mut a = app();
        a.settings.show_snippet = false;
        a.ui_list = Rect { x: 0, y: 0, width: 40, height: 20 };
        a.list_offset = 3;

        // When: message_at_row is asked for the top border row
        let hit = a.message_at_row(0);

        // Then: it returns None
        assert_eq!(hit, None);
    }

    #[test]
    fn scrolled_list_snippet_rows_use_height_two() {
        // Given: show_snippet on, messages with snippets, and a non-zero list scroll offset
        let mut a = app();
        a.settings.show_snippet = true;
        a.ui_list = Rect { x: 0, y: 0, width: 40, height: 20 };
        assert!(a.messages.len() > 3, "sample inbox needs enough rows");
        assert!(
            a.messages.iter().take(4).all(|m| !m.snippet.is_empty()),
            "sample messages need snippets for height-2 rows"
        );
        a.list_offset = 1;

        // When: message_at_row is asked for successive inner rows
        // Then: indices advance by two terminal lines per message from the offset start
        assert_eq!(a.message_at_row(1), Some(1));
        assert_eq!(a.message_at_row(2), Some(1));
        assert_eq!(a.message_at_row(3), Some(2));
        assert_eq!(a.message_at_row(4), Some(2));
    }
}

#[cfg(test)]
mod sidebar_nav_tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use crate::keymap::{Focus, KeyAction};
    use std::sync::Arc;

    fn app() -> App {
        App::new(Arc::new(InMemoryDataSource::sample()))
    }

    #[test]
    fn enter_on_collapsed_account_expands_it() {
        // Given: sidebar focus on a collapsed account header
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 1;
        a.sidebar_on_account = true;
        assert!(!a.accounts[1].expanded);

        // When: Enter is pressed
        a.dispatch(KeyAction::OpenMessage);

        // Then: that account is expanded and its folders are visible
        assert!(a.accounts[1].expanded);
    }

    #[test]
    fn enter_on_expanded_account_collapses_it() {
        // Given: sidebar focus on an expanded account header
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_on_account = true;
        assert!(a.accounts[0].expanded);

        // When: Enter is pressed
        a.dispatch(KeyAction::OpenMessage);

        // Then: that account is collapsed and its folders are hidden
        assert!(!a.accounts[0].expanded);
    }

    #[test]
    fn enter_on_folder_focuses_message_list() {
        // Given: sidebar focus on a folder row
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_folder_idx = 0;
        a.sidebar_on_account = false;

        // When: Enter is pressed
        a.dispatch(KeyAction::OpenMessage);

        // Then: focus moves to the message list
        assert_eq!(a.focus, Focus::MessageList);
    }

    #[test]
    fn right_on_collapsed_account_expands() {
        // Given: sidebar focus on a collapsed account header
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 1;
        a.sidebar_on_account = true;
        assert!(!a.accounts[1].expanded);

        // When: Right is pressed
        a.dispatch(KeyAction::PaneRight);

        // Then: that account is expanded (focus stays in sidebar)
        assert!(a.accounts[1].expanded);
        assert_eq!(a.focus, Focus::Sidebar);
    }

    #[test]
    fn right_on_expanded_account_or_folder_goes_to_list() {
        // Given: sidebar focus on an expanded account or a folder
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_on_account = true;
        assert!(a.accounts[0].expanded);

        // When: Right is pressed on expanded account
        a.dispatch(KeyAction::PaneRight);

        // Then: focus moves to the message list
        assert_eq!(a.focus, Focus::MessageList);

        // And: Right on a folder does the same
        a.focus = Focus::Sidebar;
        a.sidebar_on_account = false;
        a.sidebar_folder_idx = 0;
        a.dispatch(KeyAction::PaneRight);
        assert_eq!(a.focus, Focus::MessageList);
    }

    #[test]
    fn left_on_expanded_account_collapses() {
        // Given: sidebar focus on an expanded account header
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_on_account = true;
        assert!(a.accounts[0].expanded);

        // When: Left is pressed
        a.dispatch(KeyAction::PaneLeft);

        // Then: that account is collapsed
        assert!(!a.accounts[0].expanded);
    }

    #[test]
    fn left_on_folder_selects_parent_account() {
        // Given: sidebar focus on a folder under an account
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_folder_idx = 2;
        a.sidebar_on_account = false;

        // When: Left is pressed
        a.dispatch(KeyAction::PaneLeft);

        // Then: selection moves to that account’s header
        assert!(a.sidebar_on_account);
        assert_eq!(a.sidebar_account_idx, 0);
    }

    #[test]
    fn left_right_cycle_panes_from_list_and_reader() {
        // Given: focus on message list (or reader)
        let mut a = app();
        a.focus = Focus::MessageList;

        // When / Then: Left or Right moves Sidebar ↔ List ↔ Reader
        a.dispatch(KeyAction::PaneRight);
        assert_eq!(a.focus, Focus::Reader);
        a.dispatch(KeyAction::PaneLeft);
        assert_eq!(a.focus, Focus::MessageList);
        a.dispatch(KeyAction::PaneLeft);
        assert_eq!(a.focus, Focus::Sidebar);
        a.dispatch(KeyAction::PaneRight);
        assert_eq!(a.focus, Focus::MessageList);
    }

    #[test]
    fn jk_skips_folders_of_collapsed_accounts() {
        // Given: two accounts, second collapsed; start on last folder of first
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_on_account = false;
        a.sidebar_folder_idx = a.accounts[0].folders.len() - 1;
        assert!(!a.accounts[1].expanded);

        // When: j walks past the first account
        a.dispatch(KeyAction::Down);

        // Then: only account headers and folders of expanded accounts are visited
        assert_eq!(a.sidebar_account_idx, 1);
        assert!(a.sidebar_on_account);
    }

    #[test]
    fn jk_to_other_account_header_keeps_message_list_in_sync() {
        // Given: Personal inbox loaded, then focus on that account header (collapsed)
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_folder_idx = 0;
        a.sidebar_on_account = false;
        a.refresh_messages();
        assert!(!a.messages.is_empty(), "sample Personal inbox needs messages");
        let personal_ids: Vec<_> = a.messages.iter().map(|m| m.id).collect();
        a.accounts[0].expanded = false;
        a.sidebar_on_account = true;

        // When: j moves to the next account header
        a.dispatch(KeyAction::Down);

        // Then: cursor is on Work header and, after debounce, list matches current_folder
        assert_eq!(a.sidebar_account_idx, 1);
        assert!(a.sidebar_on_account);
        for _ in 0..=FOLDER_OPEN_DEBOUNCE_TICKS {
            a.tick();
        }
        let folder_id = a.current_folder().expect("folder under new account").id;
        let expected: Vec<_> = a.data.messages(folder_id).into_iter().map(|m| m.id).collect();
        let actual: Vec<_> = a.messages.iter().map(|m| m.id).collect();
        assert_eq!(actual, expected);
        assert_ne!(actual, personal_ids);
    }
}

#[cfg(test)]
mod stale_open_sync_tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use imt_core::FolderRole;
    use std::sync::Arc;

    fn sample_with_stale_sent() -> (InMemoryDataSource, imt_core::FolderId) {
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let sent = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Sent)
            .expect("sample has Sent");
        ds.set_folder_uid_next(sent.id, 0);
        (ds, sent.id)
    }

    #[test]
    fn opening_stale_folder_requests_sync() {
        // Given: Sent has never been envelope-synced (stale)
        let (ds, sent_id) = sample_with_stale_sent();
        let mut a = App::new(Arc::new(ds.clone()));
        let sent_idx = a.accounts[0]
            .folders
            .iter()
            .position(|f| f.id == sent_id)
            .expect("Sent in sidebar");
        let _ = ds.take_refreshes();

        // When: user opens Sent
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_on_account = false;
        a.sidebar_folder_idx = sent_idx;
        a.open_selected_folder();

        // Then: a folder sync is requested for Sent
        let refreshes = ds.take_refreshes();
        assert_eq!(refreshes, vec![(Some(a.accounts[0].account.id), Some(sent_id))]);
    }

    #[test]
    fn opening_fresh_folder_does_not_request_sync() {
        // Given: Sent is already synced (not stale)
        let ds = InMemoryDataSource::sample();
        let mut a = App::new(Arc::new(ds.clone()));
        let sent_id = a.accounts[0]
            .folders
            .iter()
            .find(|f| f.role == FolderRole::Sent)
            .map(|f| f.id)
            .expect("Sent");
        let sent_idx = a.accounts[0]
            .folders
            .iter()
            .position(|f| f.id == sent_id)
            .unwrap();
        let _ = ds.take_refreshes();

        // When: user opens Sent
        a.focus = Focus::Sidebar;
        a.sidebar_folder_idx = sent_idx;
        a.open_selected_folder();

        // Then: no sync is requested from open
        assert!(ds.take_refreshes().is_empty());
    }
}

#[cfg(test)]
mod auto_refresh_current_folder_tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use std::sync::Arc;

    #[test]
    fn auto_refresh_requests_current_folder_only() {
        // Given: sample app with auto-refresh interval elapsed
        let ds = InMemoryDataSource::sample();
        let mut a = App::new(Arc::new(ds.clone()));
        a.settings.auto_refresh_secs = 1;
        a.last_auto_refresh_tick = 0;
        a.ticks = 4; // 1s * 4 ticks/sec
        let acc_id = a.accounts[0].account.id;
        let folder_id = a.accounts[0].folders[a.sidebar_folder_idx].id;
        let _ = ds.take_refreshes();

        // When: tick fires auto-refresh
        a.tick();

        // Then: only the current folder is refreshed (not SyncAll)
        assert_eq!(
            ds.take_refreshes(),
            vec![(Some(acc_id), Some(folder_id))]
        );
    }

    #[test]
    fn auto_refresh_uses_background_lane_while_manual_refresh_uses_user_lane() {
        // Given: sample app with auto-refresh interval elapsed
        let ds = InMemoryDataSource::sample();
        let mut a = App::new(Arc::new(ds.clone()));
        a.settings.auto_refresh_secs = 1;
        a.last_auto_refresh_tick = 0;
        a.ticks = 4;
        let acc_id = a.accounts[0].account.id;
        let folder_id = a.accounts[0].folders[a.sidebar_folder_idx].id;
        let _ = ds.take_refreshes();
        let _ = ds.take_background_refreshes();

        // When: tick fires auto-refresh, then user triggers manual Refresh
        a.tick();
        let bg_after_auto = ds.take_background_refreshes();
        let _ = ds.take_refreshes();
        a.dispatch(KeyAction::Refresh);
        let bg_after_manual = ds.take_background_refreshes();
        let manual_refreshes = ds.take_refreshes();

        // Then: auto-refresh went through refresh_background and manual refresh did not
        assert_eq!(bg_after_auto, vec![(Some(acc_id), Some(folder_id))]);
        assert!(bg_after_manual.is_empty());
        assert_eq!(manual_refreshes, vec![(Some(acc_id), Some(folder_id))]);
    }
}

#[cfg(test)]
mod body_fetch_hygiene_tests {
    use super::*;
    use crate::body_fetch::{BODY_FETCH_DEBOUNCE, BODY_FETCH_RETRY_DELAY};
    use crate::data::InMemoryDataSource;
    use crate::keymap::{Focus, KeyAction};
    use std::sync::Arc;

    fn bodyless_app() -> (App, InMemoryDataSource) {
        let ds = InMemoryDataSource::sample();
        ds.clear_bodies();
        let a = App::new(Arc::new(ds.clone()));
        (a, ds)
    }

    fn await_body_fetch_debounce(a: &mut App) {
        a.poll_deadlines_at(Instant::now() + BODY_FETCH_DEBOUNCE);
    }

    #[test]
    fn sidebar_focus_does_not_request_body_fetch() {
        // Given: sidebar focus and a folder whose selected message has no cached body
        let (mut a, ds) = bodyless_app();
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_on_account = false;
        a.sidebar_folder_idx = 0;
        let _ = ds.take_body_requests();

        // When: the folder is opened / messages refreshed
        a.open_selected_folder();
        await_body_fetch_debounce(&mut a);

        // Then: no IMAP body fetch is requested
        assert!(
            ds.take_body_requests().is_empty(),
            "sidebar must not request body fetch"
        );
    }

    #[test]
    fn list_focus_requests_body_for_selected_message() {
        // Given: message list focus and a selected message with no cached body
        let (mut a, ds) = bodyless_app();
        a.focus = Focus::MessageList;
        a.refresh_body();
        let selected = a.current_message().expect("sample inbox has messages").id;
        let _ = ds.take_body_requests();
        a.reschedule_body_fetch();

        // When: body is refreshed / debounce elapses
        await_body_fetch_debounce(&mut a);

        // Then: an IMAP body fetch is requested for that message
        assert_eq!(ds.take_body_requests(), vec![selected]);
    }

    #[test]
    fn body_fetch_debounce_only_fetches_final_selection() {
        // Given: message list focus
        let (mut a, ds) = bodyless_app();
        a.focus = Focus::MessageList;
        a.refresh_messages();
        assert!(a.messages.len() >= 3, "need several messages to skim");
        let _ = ds.take_body_requests();

        // When: the selection moves across several messages before debounce elapses, then settles
        a.dispatch(KeyAction::Down);
        a.dispatch(KeyAction::Down);
        let final_id = a.current_message().expect("selected").id;
        assert!(a.next_deadline().is_some(), "debounce deadline should be exposed to event loop");
        a.poll_deadlines_at(Instant::now() + BODY_FETCH_DEBOUNCE - Duration::from_millis(50));
        assert!(ds.take_body_requests().is_empty(), "must not fire before 350ms");
        await_body_fetch_debounce(&mut a);

        // Then: only the final message gets a body fetch request
        assert_eq!(ds.take_body_requests(), vec![final_id]);
    }

    fn thread_app_with_messages(n: usize) -> (App, InMemoryDataSource, Vec<imt_core::MessageId>) {
        let (mut a, ds) = bodyless_app();
        a.refresh_messages();
        assert!(a.messages.len() >= n, "need at least {n} messages");
        let msgs: Vec<_> = a.messages.iter().take(n).cloned().collect();
        let ids: Vec<_> = msgs.iter().map(|m| m.id).collect();
        a.thread_state = Some(ThreadState {
            messages: msgs,
            selected: 0,
            scroll: 0,
        });
        a.mode = Mode::Thread;
        (a, ds, ids)
    }

    #[test]
    fn thread_open_requests_body_for_selected_message() {
        // Given: conversation view; list focus would not apply (sidebar) and
        // the thread selection is not the list's current row
        let (mut a, ds, ids) = thread_app_with_messages(2);
        a.focus = Focus::Sidebar;
        a.message_idx = 0;
        if let Some(t) = a.thread_state.as_mut() {
            t.selected = 1;
        }
        let _ = ds.take_body_requests();
        a.reschedule_body_fetch();

        // When: debounce elapses
        await_body_fetch_debounce(&mut a);

        // Then: IMAP body is requested for the selected thread message
        assert_eq!(ds.take_body_requests(), vec![ids[1]]);
    }

    #[test]
    fn thread_skim_debounce_only_fetches_final_selection() {
        // Given: conversation view with several messages (sidebar focus so
        // only the thread path may request bodies)
        let (mut a, ds, ids) = thread_app_with_messages(3);
        a.focus = Focus::Sidebar;
        let _ = ds.take_body_requests();

        // When: selection moves across members before debounce elapses, then settles
        a.dispatch(KeyAction::Down);
        a.dispatch(KeyAction::Down);
        await_body_fetch_debounce(&mut a);

        // Then: only the final selected member is fetched
        assert_eq!(ds.take_body_requests(), vec![ids[2]]);
    }

    fn await_body_fetch_retry(a: &mut App) {
        a.poll_deadlines_at(Instant::now() + BODY_FETCH_DEBOUNCE + BODY_FETCH_RETRY_DELAY);
    }

    #[test]
    fn body_fetch_retries_after_failed_request_without_selection_change() {
        // Given: list focus, body missing, first fetch already fired (and "failed"
        // — still no cache; in-memory source never fills the body)
        let (mut a, ds) = bodyless_app();
        a.focus = Focus::MessageList;
        a.refresh_body();
        let selected = a.current_message().expect("sample").id;
        let _ = ds.take_body_requests();
        a.reschedule_body_fetch();
        await_body_fetch_debounce(&mut a);
        assert_eq!(ds.take_body_requests(), vec![selected]);

        // When: selection stays the same and the retry interval elapses
        await_body_fetch_retry(&mut a);

        // Then: another IMAP body fetch is requested for the same message
        assert_eq!(ds.take_body_requests(), vec![selected]);
    }

    #[test]
    fn returning_from_sidebar_rearms_body_fetch_for_same_message() {
        // Given: list focus scheduled a body fetch, then focus moved to sidebar
        // before the debounce deadline
        let (mut a, ds) = bodyless_app();
        a.focus = Focus::MessageList;
        a.refresh_body();
        let selected = a.current_message().expect("sample").id;
        let _ = ds.take_body_requests();
        a.reschedule_body_fetch();
        a.dispatch(KeyAction::PaneLeft); // MessageList → Sidebar
        assert_eq!(a.focus, Focus::Sidebar);
        await_body_fetch_debounce(&mut a);
        assert!(
            ds.take_body_requests().is_empty(),
            "sidebar must not fire the pending list fetch"
        );

        // When: focus returns to the message list without changing selection
        a.dispatch(KeyAction::PaneRight); // Sidebar → MessageList
        assert_eq!(a.focus, Focus::MessageList);
        await_body_fetch_debounce(&mut a);

        // Then: body fetch is requested for the same message
        assert_eq!(ds.take_body_requests(), vec![selected]);
    }

    #[test]
    fn explicit_open_requests_uncached_body_immediately() {
        // Given: message list with uncached bodies after scrolling
        let (mut a, ds) = bodyless_app();
        a.focus = Focus::MessageList;
        let _ = ds.take_body_requests();
        for _ in 0..3 {
            a.dispatch(KeyAction::Down);
        }

        // When: user presses Enter to open the selected message
        a.dispatch(KeyAction::OpenMessage);

        // Then: body fetch is requested immediately without waiting for debounce
        let selected_id = a.current_message().expect("selected message").id;
        assert_eq!(ds.take_body_requests(), vec![selected_id]);
        assert!(!a.body_fetch.has_pending());
    }

    #[test]
    fn cached_message_displays_immediately_without_requesting_body_fetch() {
        // Given: sample inbox whose bodies are already cached
        let ds = InMemoryDataSource::sample();
        let mut a = App::new(Arc::new(ds.clone()));
        a.focus = Focus::MessageList;
        let _ = ds.take_body_requests();

        // When: user scrolls and debounce elapses
        a.dispatch(KeyAction::Down);
        a.dispatch(KeyAction::Down);
        await_body_fetch_debounce(&mut a);

        // Then: reader has the cached body and no fetch was requested
        assert!(a.current_body.is_some());
        assert!(ds.take_body_requests().is_empty());
    }
}

#[cfg(test)]
mod folder_open_debounce_tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use imt_core::{FolderId, FolderRole, MessageId};
    use std::sync::Arc;

    fn sample_app() -> App {
        App::new(Arc::new(InMemoryDataSource::sample()))
    }

    fn sidebar_on_inbox(a: &mut App) {
        a.focus = Focus::Sidebar;
        a.sidebar_account_idx = 0;
        a.sidebar_on_account = false;
        a.sidebar_folder_idx = 0;
        a.refresh_messages();
    }

    fn folder_idx(a: &App, role: FolderRole) -> usize {
        a.accounts[0]
            .folders
            .iter()
            .position(|f| f.role == role)
            .unwrap_or_else(|| panic!("folder {role:?}"))
    }

    fn move_sidebar_to(a: &mut App, folder_idx: usize) {
        while a.sidebar_folder_idx < folder_idx {
            a.dispatch(KeyAction::Down);
        }
    }

    fn await_folder_open_debounce(a: &mut App) {
        for _ in 0..=FOLDER_OPEN_DEBOUNCE_TICKS {
            a.tick();
        }
    }

    fn message_ids(msgs: &[imt_core::Message]) -> Vec<MessageId> {
        msgs.iter().map(|m| m.id).collect()
    }

    fn data_message_ids(a: &App, folder: FolderId) -> Vec<MessageId> {
        a.data.messages(folder).into_iter().map(|m| m.id).collect()
    }

    #[test]
    fn rapid_sidebar_moves_do_not_open_intermediate_folders() {
        // Given: sidebar focus with several folders under one account
        let mut a = sample_app();
        sidebar_on_inbox(&mut a);
        let inbox_ids = message_ids(&a.messages);
        assert!(!inbox_ids.is_empty());

        // When: ↑/↓ rapidly lands on a later folder before debounce elapses
        a.dispatch(KeyAction::Down);
        a.dispatch(KeyAction::Down);

        // Then: message list still shows the folder that was open before the burst
        assert_eq!(message_ids(&a.messages), inbox_ids);
        assert!(a.sidebar_folder_idx > 0, "cursor must have moved");
    }

    #[test]
    fn settle_after_sidebar_burst_opens_final_folder() {
        // Given: sidebar focus after a rapid ↑/↓ burst ending on Folder B (empty Sent)
        let mut a = sample_app();
        sidebar_on_inbox(&mut a);
        assert!(!a.messages.is_empty());
        let sent_idx = folder_idx(&a, FolderRole::Sent);
        move_sidebar_to(&mut a, sent_idx);
        assert_eq!(a.sidebar_folder_idx, sent_idx);
        assert!(!a.messages.is_empty(), "still showing prior folder before settle");

        // When: debounce elapses with no further move
        await_folder_open_debounce(&mut a);

        // Then: message list shows Folder B
        let sent_id = a.accounts[0].folders[sent_idx].id;
        assert_eq!(message_ids(&a.messages), data_message_ids(&a, sent_id));
    }

    #[test]
    fn rapid_moves_do_not_sync_intermediate_stale_folders() {
        // Given: several stale folders in the sidebar
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let folders = ds.folders(acc);
        let archive = folders.iter().find(|f| f.role == FolderRole::Archive).unwrap().id;
        let sent = folders.iter().find(|f| f.role == FolderRole::Sent).unwrap().id;
        ds.set_folder_uid_next(archive, 0);
        ds.set_folder_uid_next(sent, 0);
        let mut a = App::new(Arc::new(ds.clone()));
        sidebar_on_inbox(&mut a);
        let _ = ds.take_refreshes();
        let sent_idx = a.accounts[0].folders.iter().position(|f| f.id == sent).unwrap();

        // When: ↑/↓ rapidly passes them and stops on one stale folder, then debounce elapses
        move_sidebar_to(&mut a, sent_idx);
        assert!(ds.take_refreshes().is_empty(), "no sync during the burst");
        await_folder_open_debounce(&mut a);

        // Then: only that final folder gets a sync request
        assert_eq!(ds.take_refreshes(), vec![(Some(acc), Some(sent))]);
    }

    #[test]
    fn click_opens_folder_immediately() {
        // Given: sidebar with another folder not currently open
        use ratatui::layout::Rect;
        let mut a = sample_app();
        a.ui_sidebar = Rect {
            x: 0,
            y: 0,
            width: 24,
            height: 20,
        };
        a.sidebar_folder_idx = 0;
        a.refresh_messages();
        assert!(!a.messages.is_empty());
        let sent_idx = folder_idx(&a, FolderRole::Sent);
        // Account header at row 1; folders start at row 2.
        let sent_row = 2 + sent_idx as u16;

        // When: that folder is clicked
        a.mouse_click(1, sent_row);

        // Then: its message list is loaded without waiting for debounce
        let sent_id = a.accounts[0].folders[sent_idx].id;
        assert_eq!(message_ids(&a.messages), data_message_ids(&a, sent_id));
        assert!(a.folder_open_after_tick.is_none());
    }

    #[test]
    fn enter_opens_pending_folder_immediately() {
        // Given: sidebar on Sent with a pending debounced open
        let mut a = sample_app();
        sidebar_on_inbox(&mut a);
        let sent_idx = folder_idx(&a, FolderRole::Sent);
        move_sidebar_to(&mut a, sent_idx);
        assert!(a.folder_open_after_tick.is_some());
        assert!(!a.messages.is_empty(), "still prior folder until commit");

        // When: Enter focuses the message list
        a.dispatch(KeyAction::OpenMessage);

        // Then: open runs immediately (no debounce wait)
        assert_eq!(a.focus, Focus::MessageList);
        let sent_id = a.accounts[0].folders[sent_idx].id;
        assert_eq!(message_ids(&a.messages), data_message_ids(&a, sent_id));
        assert!(a.folder_open_after_tick.is_none());
    }

    #[test]
    fn settle_on_fresh_folder_loads_without_sync() {
        // Given: a non-stale folder and a pending debounced open for it
        let ds = InMemoryDataSource::sample();
        let mut a = App::new(Arc::new(ds.clone()));
        sidebar_on_inbox(&mut a);
        let sent_idx = folder_idx(&a, FolderRole::Sent);
        let sent_id = a.accounts[0].folders[sent_idx].id;
        assert!(!a.accounts[0].folders[sent_idx].is_stale());
        move_sidebar_to(&mut a, sent_idx);
        let _ = ds.take_refreshes();
        assert!(a.folder_open_after_tick.is_some());

        // When: debounce elapses
        await_folder_open_debounce(&mut a);

        // Then: messages load and no sync is requested
        assert_eq!(message_ids(&a.messages), data_message_ids(&a, sent_id));
        assert!(ds.take_refreshes().is_empty());
    }
}

#[cfg(test)]
mod message_list_pagination_tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use crate::ui::list::format_list_title;
    use ratatui::layout::Rect;
    use std::sync::Arc;

    fn app_with_truncated_inbox() -> (InMemoryDataSource, App, FolderId) {
        let ds = InMemoryDataSource::sample();
        let mut a = App::new(Arc::new(ds.clone()));
        let folder_id = a.current_folder().expect("inbox").id;
        let total = (a.messages.len() as u32) + 500;
        ds.set_folder_message_count(folder_id, total);
        a.tick();
        a.focus = Focus::MessageList;
        let _ = ds.take_load_more_calls();
        (ds, a, folder_id)
    }

    #[test]
    fn moving_down_to_last_loaded_message_requests_load_more() {
        // Given: folder with more messages on disk than currently loaded
        let (ds, mut a, folder_id) = app_with_truncated_inbox();
        let last_idx = a.messages.len() - 1;
        a.message_idx = last_idx - 1;

        // When: user presses Down to reach the last loaded message
        a.dispatch(KeyAction::Down);

        // Then: load_more_messages is requested for the current folder
        assert_eq!(a.message_idx, last_idx);
        assert_eq!(ds.take_load_more_calls(), vec![folder_id]);
    }

    #[test]
    fn page_down_bottom_and_scroll_wheel_request_load_more() {
        // Given: folder with more messages than currently loaded
        let (ds, mut a, folder_id) = app_with_truncated_inbox();
        a.ui_list = Rect::new(0, 0, 40, 20);

        // When: user presses PageDown to the end
        a.message_idx = a.messages.len().saturating_sub(5);
        a.dispatch(KeyAction::PageDown);
        // Then: load_more_messages is triggered
        assert_eq!(ds.take_load_more_calls(), vec![folder_id]);

        // When: user jumps to Bottom (G)
        a.message_idx = 0;
        a.dispatch(KeyAction::Bottom);
        // Then: load_more_messages is triggered
        assert_eq!(ds.take_load_more_calls(), vec![folder_id]);

        // When: user scrolls mouse wheel down at the bottom
        a.scroll_at(5, 5, 3);
        // Then: load_more_messages is triggered
        assert_eq!(ds.take_load_more_calls(), vec![folder_id]);
    }

    #[test]
    fn reaching_bottom_does_not_load_more_when_all_messages_are_loaded() {
        // Given: folder where loaded messages equal folder.message_count
        let ds = InMemoryDataSource::sample();
        let mut a = App::new(Arc::new(ds.clone()));
        let folder_id = a.current_folder().expect("inbox").id;
        ds.set_folder_message_count(folder_id, a.messages.len() as u32);
        a.tick();
        a.focus = Focus::MessageList;
        let _ = ds.take_load_more_calls();

        // When: user jumps to the bottom and presses Down
        a.dispatch(KeyAction::Bottom);
        a.dispatch(KeyAction::Down);

        // Then: no load_more_messages call is issued
        assert!(ds.take_load_more_calls().is_empty());
    }

    #[test]
    fn list_title_shows_loaded_vs_total_and_loading_spinner() {
        // Given: folder with 500 loaded out of 88094 total
        let truncated = format_list_title("INBOX", 12, 500, 88094, false, '⠋');
        let loading = format_list_title("INBOX", 12, 500, 88094, true, '⠋');
        let complete = format_list_title("INBOX", 12, 50, 50, false, '⠋');

        // Then: truncated shows loaded/total, loading adds spinner, complete omits ratio
        assert_eq!(truncated, " INBOX (12 unread · 500/88094) ");
        assert_eq!(loading, " INBOX (12 unread · 500/88094 ⠋ loading...) ");
        assert_eq!(complete, " INBOX (12 unread) ");
    }

    #[test]
    fn filtered_and_account_wide_views_do_not_trigger_load_more() {
        // Given: a folder with more messages on disk than loaded
        let (ds, mut a, _folder_id) = app_with_truncated_inbox();
        let needle = a.messages[0].headers.subject.clone();

        // When: a search filter is active and user jumps to bottom of filtered hits
        a.search_input = tui_input::Input::from(needle);
        a.apply_message_filter();
        a.dispatch(KeyAction::Bottom);

        // Then: no load_more_messages call is issued for the filtered view
        assert!(ds.take_load_more_calls().is_empty());

        // When: filter is cleared and user selects the account header (account-wide corpus)
        a.clear_message_filter();
        a.sidebar_on_account = true;
        a.refresh_messages();
        a.dispatch(KeyAction::Bottom);

        // Then: no load_more_messages call is issued for an account-wide view
        assert!(ds.take_load_more_calls().is_empty());
    }
}

#[cfg(test)]
mod search_list_filter_tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use crate::keymap::{Focus, KeyAction, Mode};
    use imt_core::FolderRole;
    use std::sync::Arc;
    use tui_input::Input;

    fn app() -> App {
        App::new(Arc::new(InMemoryDataSource::sample()))
    }

    /// Account header selected; unique subject inserted in Sent. Returns (app, sent folder, message id).
    fn app_account_with_sent(unique: &str) -> (App, imt_core::Folder, imt_core::MessageId) {
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let sent = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Sent)
            .unwrap();
        let id = ds.insert_test_message(sent.id, unique);
        let mut a = App::new(Arc::new(ds));
        a.sidebar_on_account = true;
        a.sidebar_account_idx = 0;
        a.refresh_messages();
        (a, sent, id)
    }

    fn activate_search(a: &mut App, query: &str) {
        a.dispatch(KeyAction::Search);
        a.search_input = Input::new(query.to_string());
        a.run_search();
    }

    #[test]
    fn search_waits_for_typing_to_stop_but_enter_applies_it_immediately() {
        use crossterm::event::{KeyCode, KeyModifiers};
        // Given a user editing a new filter.
        let mut a = app();
        a.dispatch(KeyAction::Search);
        let before = a.messages.len();
        // When several keys arrive before the debounce deadline.
        for c in "zzzzzz".chars() {
            a.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        // Then Enter flushes the pending filter before opening any stale result.
        assert_eq!(a.messages.len(), before);
        a.dispatch(KeyAction::OpenMessage);
        assert!(a.messages.is_empty());
        assert!(a.search_due.is_none());
    }

    #[test]
    fn search_applies_on_tick_after_typing_stops() {
        // Given a pending query with an elapsed debounce interval.
        let mut a = app();
        a.dispatch(KeyAction::Search);
        a.search_input = Input::new("zzzzzz".into());
        a.search_due = Some(Instant::now());
        // When the UI ticks without further input.
        a.tick();
        // Then only matches for the final query remain.
        assert!(a.messages.is_empty());
        assert!(a.search_due.is_none());
    }

    #[test]
    fn search_filters_list_to_matches_only() {
        // Given: a folder with some messages matching a query and some that do not
        let mut a = app();
        let full_len = a.messages.len();
        assert!(full_len > 1, "sample inbox needs multiple messages");
        let needle = a.messages[0].headers.subject.clone();
        assert!(
            a.messages.iter().any(|m| m.headers.subject != needle),
            "need at least one non-matching subject"
        );

        // When: the user runs / search with that query
        activate_search(&mut a, &needle);

        // Then: the message list shows only the matching messages
        assert!(!a.messages.is_empty());
        assert!(a.messages.len() < full_len);
        assert!(a.messages.iter().all(|m| {
            format!(
                "{} {} {}",
                m.headers.subject,
                m.headers
                    .from
                    .iter()
                    .map(|x| x.format())
                    .collect::<Vec<_>>()
                    .join(" "),
                m.snippet
            )
            .to_lowercase()
            .contains(&needle.to_lowercase())
        }));
    }

    #[test]
    fn jk_moves_only_among_filtered_rows() {
        // Given: Enter kept a filter with at least two hits; Normal mode on the list
        let mut a = app();
        a.focus = Focus::MessageList;
        activate_search(&mut a, "a");
        assert!(a.messages.len() >= 2, "need at least two filtered hits");
        a.dispatch(KeyAction::OpenMessage); // Enter: keep filter
        assert_eq!(a.mode, Mode::Normal);
        let filtered_len = a.messages.len();
        a.message_idx = 0;

        // When: the user presses j then k (Down/Up in Normal)
        a.dispatch(KeyAction::Down);
        assert_eq!(a.message_idx, 1);
        a.dispatch(KeyAction::Up);

        // Then: selection moves only among the visible matching rows
        assert_eq!(a.message_idx, 0);
        assert_eq!(a.messages.len(), filtered_len);
        a.message_idx = filtered_len - 1;
        a.dispatch(KeyAction::Down);
        assert_eq!(a.message_idx, filtered_len - 1, "cannot move past last filtered row");
    }

    #[test]
    fn esc_after_enter_clears_kept_filter() {
        // Given: Enter left Normal mode with an active filter
        let mut a = app();
        a.focus = Focus::MessageList;
        let full_len = a.all_messages.len();
        let needle = a.all_messages[0].headers.subject.clone();
        activate_search(&mut a, &needle);
        a.dispatch(KeyAction::OpenMessage);
        assert_eq!(a.mode, Mode::Normal);
        assert!(a.message_filter_active());
        assert!(a.messages.len() < full_len);

        // When: Esc on the message list
        a.dispatch(KeyAction::BackToList);

        // Then: filter clears and the full corpus returns
        assert!(!a.message_filter_active());
        assert!(a.search_input.value().is_empty());
        assert_eq!(a.messages.len(), full_len);
    }

    #[test]
    fn slash_prefills_kept_filter_for_refine() {
        // Given: a kept filter after Enter
        let mut a = app();
        activate_search(&mut a, "invoice");
        a.dispatch(KeyAction::OpenMessage);
        assert_eq!(a.mode, Mode::Normal);
        assert_eq!(a.search_input.value(), "invoice");

        // When: pressing / again
        a.dispatch(KeyAction::Search);

        // Then: search mode reopens with the same query (refine, do not wipe)
        assert_eq!(a.mode, Mode::Search);
        assert_eq!(a.search_input.value(), "invoice");
        assert!(a.message_filter_active());
    }

    #[test]
    fn typing_filter_keeps_selected_message_when_still_matching() {
        // Given: a selected message whose subject is a unique needle
        let mut a = app();
        let needle = a.messages[0].headers.subject.clone();
        let id = a.messages[0].id;
        a.message_idx = 0;

        // When: the user filters to that subject
        activate_search(&mut a, &needle);

        // Then: the same message stays selected if it still matches
        assert_eq!(a.current_message().map(|m| m.id), Some(id));
    }

    #[test]
    fn landing_on_account_header_loads_account_corpus() {
        // Given: Inbox selected (folder corpus)
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let sent = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Sent)
            .unwrap();
        ds.insert_test_message(sent.id, "OnlyInSentForAccountLandXYZ");
        let mut a = App::new(Arc::new(ds));
        a.sidebar_on_account = false;
        a.sidebar_folder_idx = a.accounts[0]
            .folders
            .iter()
            .position(|f| f.role == FolderRole::Inbox)
            .unwrap();
        a.refresh_messages();
        let folder_len = a.messages.len();

        // When: sidebar moves up onto the account header and settles
        a.focus = Focus::Sidebar;
        a.dispatch(KeyAction::Up);
        assert!(a.sidebar_on_account);
        for _ in 0..=FOLDER_OPEN_DEBOUNCE_TICKS {
            a.tick();
        }

        // Then: corpus is account-wide (includes Sent)
        assert!(a.messages.len() > folder_len);
        assert!(a
            .messages
            .iter()
            .any(|m| m.headers.subject.contains("OnlyInSentForAccountLandXYZ")));
    }

    #[test]
    fn after_date_operator_filters_list() {
        // Given: inbox messages straddling a local calendar day
        use chrono::{Local, NaiveDate, TimeZone, Utc};
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let inbox = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let day = NaiveDate::from_ymd_opt(2024, 6, 15).unwrap();
        let day_start = Local
            .from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .unwrap()
            .with_timezone(&Utc);
        let ids: Vec<_> = {
            let msgs = ds.messages(inbox);
            assert!(msgs.len() >= 2);
            msgs.iter().map(|m| m.id).collect()
        };
        for id in &ids {
            ds.set_test_internal_date(*id, day_start - chrono::Duration::days(30));
        }
        ds.set_test_internal_date(ids[0], day_start - chrono::Duration::seconds(1));
        ds.set_test_internal_date(ids[1], day_start);
        let kept = ids[1];
        let mut a = App::new(Arc::new(ds));
        a.sidebar_folder_idx = a.accounts[0]
            .folders
            .iter()
            .position(|f| f.role == FolderRole::Inbox)
            .unwrap();
        a.refresh_messages();

        // When: / search uses after:2024-06-15
        activate_search(&mut a, "after:2024-06-15");

        // Then: only the on-or-after message remains in the list
        assert_eq!(a.messages.len(), 1);
        assert_eq!(a.messages[0].id, kept);
    }

    #[test]
    fn esc_restores_full_folder_list() {
        // Given: a filtered search list showing a subset of the folder
        let mut a = app();
        let full_len = a.all_messages.len();
        let needle = a.all_messages[0].headers.subject.clone();
        activate_search(&mut a, &needle);
        assert!(a.messages.len() < full_len);

        // When: the user clears or cancels search (Esc)
        a.dispatch(KeyAction::BackToList);

        // Then: the full folder message list is shown again
        assert_eq!(a.mode, Mode::Normal);
        assert_eq!(a.messages.len(), full_len);
        assert!(a.search_input.value().is_empty());
    }

    #[test]
    fn esc_on_account_search_restores_account_corpus() {
        // Given: account-scoped search filtered to one Sent hit
        let (mut a, _, _) = app_account_with_sent("EscRestoresAccountXYZ");
        let full_len = a.all_messages.len();
        activate_search(&mut a, "EscRestoresAccountXYZ");
        assert_eq!(a.messages.len(), 1);
        assert!(full_len > 1);

        // When: Esc clears search
        a.dispatch(KeyAction::BackToList);

        // Then: full account corpus is back; still on the account header
        assert_eq!(a.mode, Mode::Normal);
        assert!(a.sidebar_on_account);
        assert_eq!(a.messages.len(), full_len);
        assert!(a.search_input.value().is_empty());
    }

    #[test]
    fn empty_query_shows_full_list() {
        // Given: search mode open with an empty query
        let mut a = app();
        let full_len = a.messages.len();
        a.dispatch(KeyAction::Search);

        // When: the list is shown (empty query)
        a.run_search();

        // Then: all folder messages remain visible
        assert_eq!(a.messages.len(), full_len);
    }

    #[test]
    fn no_matches_shows_empty_list() {
        // Given: a folder with messages and a query that matches none
        let mut a = app();
        assert!(!a.messages.is_empty());

        // When: the user runs that search
        activate_search(&mut a, "zzznomatchzzz");

        // Then: the message list is empty and j/k do not select a hidden message
        assert!(a.messages.is_empty());
        assert!(a.current_message().is_none());
        a.focus = Focus::MessageList;
        a.dispatch(KeyAction::Down);
        assert!(a.current_message().is_none());
    }

    #[test]
    fn enter_keeps_filtered_list() {
        // Given: an active filtered search with matches
        let mut a = app();
        let needle = a.messages[0].headers.subject.clone();
        activate_search(&mut a, &needle);
        let filtered_len = a.messages.len();
        assert!(filtered_len > 0);

        // When: the user presses Enter
        a.dispatch(KeyAction::OpenMessage);

        // Then: leave search mode without restoring the full unfiltered list
        assert_eq!(a.mode, Mode::Normal);
        assert_eq!(a.messages.len(), filtered_len);
    }

    #[test]
    fn arrows_move_selection_while_search_mode_active() {
        // Given: search mode still open with at least two filtered hits
        let mut a = app();
        activate_search(&mut a, "a");
        assert!(a.messages.len() >= 2);
        assert_eq!(a.mode, Mode::Search);
        a.message_idx = 0;
        let q = a.search_input.value().to_string();

        // When: Down then Up while still in search mode
        a.dispatch(KeyAction::Down);
        assert_eq!(a.message_idx, 1);
        assert_eq!(a.mode, Mode::Search);
        a.dispatch(KeyAction::Up);

        // Then: selection moves among hits without leaving search or changing the query
        assert_eq!(a.message_idx, 0);
        assert_eq!(a.mode, Mode::Search);
        assert_eq!(a.search_input.value(), q);
    }

    #[test]
    fn folder_search_ignores_hits_only_in_other_folders() {
        // Given: Inbox selected; a unique subject exists only in Sent
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let sent = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Sent)
            .unwrap();
        let unique = "UniqueSentOnlySubjectXYZ";
        ds.insert_test_message(sent.id, unique);
        let mut a = App::new(Arc::new(ds));
        a.sidebar_on_account = false;
        a.sidebar_folder_idx = a.accounts[0]
            .folders
            .iter()
            .position(|f| f.role == FolderRole::Inbox)
            .unwrap();
        a.refresh_messages();
        assert!(a.messages.iter().all(|m| !m.headers.subject.contains(unique)));

        // When: searching that subject from Inbox
        activate_search(&mut a, unique);

        // Then: Inbox list stays empty (hit is not in this folder)
        assert!(a.messages.is_empty());
        assert!(a.search_results.is_empty());
    }

    #[test]
    fn account_search_includes_hits_from_all_folders() {
        // Given: account header selected; unique subject only in Sent
        let unique = "UniqueAccountWideSubjectXYZ";
        let (mut a, sent, sent_id) = app_account_with_sent(unique);

        // When: searching that subject with the account selected
        activate_search(&mut a, unique);

        // Then: the hit appears even though it is not in Inbox
        assert_eq!(a.messages.len(), 1);
        assert_eq!(a.messages[0].id, sent_id);
        assert_eq!(a.messages[0].folder_id, sent.id);
    }

    #[test]
    fn account_search_exposes_folder_label_on_hits() {
        // Given: account-scoped search with a hit in Sent
        let unique = "UniqueFolderLabelSubjectXYZ";
        let (mut a, sent, _) = app_account_with_sent(unique);
        activate_search(&mut a, unique);
        assert_eq!(a.messages.len(), 1);

        // When: asking for the list folder label of the hit
        let label = a.list_folder_label(a.messages[0].folder_id);

        // Then: the Sent folder name is shown (so mixed hits are unambiguous)
        assert_eq!(label.as_deref(), Some(sent.name.as_str()));
    }

    #[test]
    fn tick_keeps_account_wide_corpus_on_account_header() {
        // Given: account header selected; Inbox + Sent both have mail
        let (mut a, _, _) = app_account_with_sent("TickKeepsSentMsg");
        let before = a.all_messages.len();
        let folder_ids: std::collections::HashSet<_> =
            a.all_messages.iter().map(|m| m.folder_id).collect();
        assert!(folder_ids.len() > 1, "need hits in more than one folder");

        // When: a tick refreshes from the data source
        a.tick();

        // Then: corpus stays account-wide (not collapsed to the under-cursor folder)
        assert_eq!(a.all_messages.len(), before);
        let after_folders: std::collections::HashSet<_> =
            a.all_messages.iter().map(|m| m.folder_id).collect();
        assert_eq!(after_folders, folder_ids);
    }

    #[test]
    fn account_scoped_list_title_names_the_account() {
        // Given: sidebar on the account header with messages loaded
        let mut a = app();
        a.sidebar_on_account = true;
        a.sidebar_account_idx = 0;
        a.refresh_messages();
        let account_name = a.accounts[0].account.display_name.clone();

        // When: asking for the list pane title
        let title = a.list_pane_title();

        // Then: it names the account and signals all-folders scope
        assert!(
            title.contains(&account_name),
            "title={title:?} should include account {account_name:?}"
        );
        assert!(
            title.to_lowercase().contains("all"),
            "title={title:?} should signal account-wide scope"
        );
    }

    #[test]
    fn opening_account_search_hit_switches_to_message_folder() {
        // Given: account search hit in Sent, selected, left search mode (filter kept)
        let unique = "UniqueOpenSwitchSubjectXYZ";
        let (mut a, sent, sent_id) = app_account_with_sent(unique);
        activate_search(&mut a, unique);
        a.mode = Mode::Normal;
        a.focus = Focus::MessageList;
        a.message_idx = 0;
        assert_eq!(a.messages[0].id, sent_id);

        // When: opening the message
        a.dispatch(KeyAction::OpenMessage);

        // Then: sidebar lands on Sent; reader opens; selection kept
        assert!(!a.sidebar_on_account);
        assert_eq!(a.current_folder().map(|f| f.id), Some(sent.id));
        assert_eq!(a.focus, Focus::Reader);
        assert_eq!(a.current_message().map(|m| m.id), Some(sent_id));
    }

    #[test]
    fn mouse_open_account_hit_switches_to_message_folder() {
        // Given: account-wide list with a Sent hit selected (filter kept after Enter)
        use ratatui::layout::Rect;
        let unique = "UniqueMouseOpenSwitchXYZ";
        let (mut a, sent, sent_id) = app_account_with_sent(unique);
        activate_search(&mut a, unique);
        a.mode = Mode::Normal;
        a.message_idx = 0;
        a.settings.show_snippet = false;
        a.ui_list = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 20,
        };
        assert_eq!(a.messages[0].id, sent_id);
        assert!(a.sidebar_on_account);

        // When: clicking the first list row
        a.mouse_click(1, 1);

        // Then: same as keyboard open — sidebar on Sent, reader focused
        assert!(!a.sidebar_on_account);
        assert_eq!(a.current_folder().map(|f| f.id), Some(sent.id));
        assert_eq!(a.focus, Focus::Reader);
        assert_eq!(a.current_message().map(|m| m.id), Some(sent_id));
    }

    #[test]
    fn no_matches_filter_is_marked_active() {
        // Given: a query that matches nothing
        let mut a = app();
        activate_search(&mut a, "zzznomatchzzz");

        // When: checking filter state for empty-list UI copy
        // Then: filter is active so the list can show "(no matches)" instead of "(no messages)"
        assert!(a.messages.is_empty());
        assert!(a.message_filter_active());
    }

    #[test]
    fn tick_keeps_nearby_selection_when_filtered_id_vanishes() {
        // Given: filtered list with selection on the last hit; that message vanishes from the folder
        let ds = InMemoryDataSource::sample();
        let mut a = App::new(Arc::new(ds.clone()));
        activate_search(&mut a, "a");
        assert!(a.messages.len() >= 2);
        a.message_idx = a.messages.len() - 1;
        let prev_idx = a.message_idx;
        let gone_id = a.messages[prev_idx].id;
        ds.delete_message(gone_id).unwrap();

        // When: tick refreshes from the data source and re-applies the active search filter
        a.tick();

        // Then: selection stays near the previous index (not forced to 0)
        assert_eq!(a.message_idx, prev_idx.min(a.messages.len().saturating_sub(1)));
        assert_ne!(a.current_message().map(|m| m.id), Some(gone_id));
    }

    #[test]
    fn overlay_match_count_is_visible_list_not_global_hits() {
        // Given: folder-scoped search (Inbox) while another folder also has a hit
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let sent = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Sent)
            .unwrap();
        let unique = "OverlayCountOnlyInSentXYZ";
        ds.insert_test_message(sent.id, unique);
        let mut a = App::new(Arc::new(ds));
        a.sidebar_on_account = false;
        a.sidebar_folder_idx = a.accounts[0]
            .folders
            .iter()
            .position(|f| f.role == FolderRole::Inbox)
            .unwrap();
        a.refresh_messages();

        // When: searching a needle that exists only in Sent
        activate_search(&mut a, unique);

        // Then: visible list and search_results stay empty (scoped to Inbox, not global)
        assert!(a.messages.is_empty());
        assert!(a.search_results.is_empty());
        assert_eq!(a.messages.len(), a.search_results.len());
    }

    #[test]
    fn ignored_only_date_token_shows_full_folder() {
        // Given: a full folder list
        let mut a = app();
        let full_len = a.messages.len();
        assert!(full_len > 0);

        // When: search is only an unparseable date operator
        activate_search(&mut a, "after:nope");

        // Then: the token is ignored and the full folder list stays visible
        assert_eq!(a.messages.len(), full_len);
    }

    #[test]
    fn multi_token_query_requires_every_token() {
        // Given: a subject that contains one word but not another
        let mut a = app();
        let subject = a.messages[0].headers.subject.clone();
        let first = subject.split_whitespace().next().unwrap_or("x").to_string();
        let query = format!("{first} zzznomatchzzz");

        // When: search requires both tokens
        activate_search(&mut a, &query);

        // Then: no rows match (AND semantics, not a single substring of the whole query)
        assert!(a.messages.is_empty());
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use imt_core::{Draft, MessageBody, MessageId};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct FakeQueueDataSource {
        inner: InMemoryDataSource,
        state: Arc<Mutex<FakeQueueState>>,
    }

    struct FakeQueueState {
        base_status: String,
        uncached: HashSet<MessageId>,
        in_flight_bodies: HashSet<MessageId>,
        active_command: Option<&'static str>,
    }

    impl FakeQueueDataSource {
        fn with_second_message_uncached() -> (Self, MessageId) {
            let inner = InMemoryDataSource::sample();
            let acc = inner.accounts()[0].id;
            let inbox = inner.folders(acc)[0].id;
            let second_msg = inner.messages(inbox)[1].id;
            let mut uncached = HashSet::new();
            uncached.insert(second_msg);
            (
                Self {
                    inner,
                    state: Arc::new(Mutex::new(FakeQueueState {
                        base_status: "idle".to_string(),
                        uncached,
                        in_flight_bodies: HashSet::new(),
                        active_command: None,
                    })),
                },
                second_msg,
            )
        }

        fn set_base_status(&self, status: &str) {
            self.state.lock().unwrap().base_status = status.to_string();
        }

        fn complete_body_fetch(&self, id: MessageId) {
            let mut st = self.state.lock().unwrap();
            st.uncached.remove(&id);
            st.in_flight_bodies.remove(&id);
        }

        fn complete_command(&self) {
            self.state.lock().unwrap().active_command = None;
        }
    }

    impl DataSource for FakeQueueDataSource {
        fn accounts(&self) -> Vec<Account> { self.inner.accounts() }
        fn folders(&self, account: AccountId) -> Vec<imt_core::Folder> { self.inner.folders(account) }
        fn messages(&self, folder: FolderId) -> Vec<Message> {
            let uncached = self.state.lock().unwrap().uncached.clone();
            self.inner
                .messages(folder)
                .into_iter()
                .map(|mut m| {
                    if uncached.contains(&m.id) {
                        m.body = None;
                    }
                    m
                })
                .collect()
        }
        fn message_body(&self, message: MessageId) -> Option<MessageBody> {
            if self.state.lock().unwrap().uncached.contains(&message) {
                return None;
            }
            self.inner.message_body(message)
        }
        fn request_body(&self, message: MessageId) {
            let mut st = self.state.lock().unwrap();
            if st.uncached.contains(&message) {
                st.in_flight_bodies.insert(message);
            }
        }
        fn is_body_fetch_in_flight(&self, message: MessageId) -> bool {
            self.state.lock().unwrap().in_flight_bodies.contains(&message)
        }
        fn save_draft(&self, draft: &Draft) -> anyhow::Result<()> {
            self.state.lock().unwrap().active_command = Some("saving draft");
            self.inner.save_draft(draft)
        }
        fn send(&self, draft: &Draft) -> anyhow::Result<()> {
            self.state.lock().unwrap().active_command = Some("sending");
            self.inner.send(draft)
        }
        fn mark_read(&self, message: MessageId) {
            self.state.lock().unwrap().active_command = Some("updating");
            self.inner.mark_read(message);
        }
        fn set_flagged(&self, message: MessageId, flagged: bool) {
            self.state.lock().unwrap().active_command = Some("updating");
            self.inner.set_flagged(message, flagged);
        }
        fn search(&self, query: &str) -> Vec<MessageId> { self.inner.search(query) }
        fn status(&self) -> String {
            let st = self.state.lock().unwrap();
            let mut parts = Vec::new();
            if st.base_status != "idle" && !st.base_status.is_empty() && st.base_status != "connected" {
                parts.push(st.base_status.clone());
            }
            if let Some(cmd) = st.active_command {
                parts.push(cmd.to_string());
            }
            match st.in_flight_bodies.len() {
                0 => {}
                1 => parts.push("fetching body".to_string()),
                n => parts.push(format!("fetching ({n})")),
            }
            if parts.is_empty() {
                st.base_status.clone()
            } else {
                parts.join(" · ")
            }
        }
    }

    fn given_app_with_uncached_second_message() -> (App, FakeQueueDataSource, MessageId) {
        let (ds, uncached_id) = FakeQueueDataSource::with_second_message_uncached();
        let app = App::new(Arc::new(ds.clone()));
        (app, ds, uncached_id)
    }

    fn given_app_with_compose_open() -> (App, FakeQueueDataSource) {
        let (mut app, ds, _) = given_app_with_uncached_second_message();
        app.start_compose_new();
        (app, ds)
    }

    fn when_user_opens_next_message(app: &mut App) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::empty()));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()));
    }

    fn when_user_sends_compose(app: &mut App) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    }

    fn when_backend_status_changes_and_app_ticks(app: &mut App, ds: &FakeQueueDataSource, status: &str) {
        ds.set_base_status(status);
        app.tick();
    }

    fn when_fetch_completes_and_app_ticks(app: &mut App, ds: &FakeQueueDataSource, id: MessageId) {
        ds.complete_body_fetch(id);
        app.tick();
    }

    fn when_command_completes_and_app_ticks(app: &mut App, ds: &FakeQueueDataSource) {
        ds.complete_command();
        app.tick();
    }

    fn when_status_bar_renders(app: &App) -> String {
        let backend = TestBackend::new(220, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| crate::ui::status::render(f, f.area(), app)).unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.width).map(|x| buf[(x, 0)].symbol()).collect::<String>()
    }

    fn then_app_status_and_busy_are(app: &App, expected_status: &str, expected_busy: bool) {
        assert_eq!(app.backend_status, expected_status);
        assert_eq!(app.is_busy(), expected_busy, "unexpected is_busy() for {expected_status:?}");
    }

    fn then_rendered_bar_contains(rendered: &str, expected: &str) {
        assert!(rendered.contains(expected), "rendered status bar {rendered:?} missing {expected:?}");
    }

    fn then_rendered_bar_excludes_spinner(rendered: &str, app: &App) {
        assert!(!rendered.contains(app.spinner_frame()), "rendered idle bar unexpectedly contained spinner: {rendered:?}");
    }

    #[test]
    fn opening_uncached_message_immediately_shows_fetching_and_returns_to_idle_when_done() {
        // Verifies that opening an uncached message updates backend_status to "fetching body"
        // immediately (without a 250ms tick delay) and returns to "idle" once the fetch finishes.
        let (mut app, ds, uncached_id) = given_app_with_uncached_second_message();

        when_user_opens_next_message(&mut app);
        then_app_status_and_busy_are(&app, "fetching body", true);

        when_fetch_completes_and_app_ticks(&mut app, &ds, uncached_id);
        then_app_status_and_busy_are(&app, "idle", false);
    }

    #[test]
    fn sending_draft_immediately_shows_sending_until_worker_finishes() {
        // Verifies that sending a draft updates backend_status to "sending" immediately
        // and returns to "idle" on the tick after background send completes.
        let (mut app, ds) = given_app_with_compose_open();

        when_user_sends_compose(&mut app);
        then_app_status_and_busy_are(&app, "sending", true);

        when_command_completes_and_app_ticks(&mut app, &ds);
        then_app_status_and_busy_are(&app, "idle", false);
    }

    #[test]
    fn tick_marks_app_busy_for_active_queue_states_without_connection_false_positives() {
        // Verifies that App::is_busy() is true across active fetch/sync/command states,
        // and false for "idle", "connected", and "disconnected: ..." states.
        let (mut app, ds, _) = given_app_with_uncached_second_message();

        for busy in [
            "fetching body",
            "fetching (2)",
            "syncing",
            "syncing · fetching (2)",
            "connecting",
            "disconnected: eof · fetching body",
            "sending",
            "saving draft",
            "moving",
            "emptying trash",
            "updating",
        ] {
            when_backend_status_changes_and_app_ticks(&mut app, &ds, busy);
            then_app_status_and_busy_are(&app, busy, true);
        }

        for quiet in ["idle", "connected", "disconnected: fetch timeout"] {
            when_backend_status_changes_and_app_ticks(&mut app, &ds, quiet);
            then_app_status_and_busy_are(&app, quiet, false);
        }
    }

    #[test]
    fn status_bar_renders_spinner_and_queue_state_when_busy_and_idle_when_drained() {
        // Verifies that ui::status::render displays the spinner and active fetch state while busy,
        // and renders "idle" without a spinner once the queue drains.
        let (mut app, ds, _) = given_app_with_uncached_second_message();

        when_backend_status_changes_and_app_ticks(&mut app, &ds, "syncing · fetching (2)");
        let busy_bar = when_status_bar_renders(&app);
        then_rendered_bar_contains(&busy_bar, &format!("{} syncing · fetching (2)", app.spinner_frame()));

        when_backend_status_changes_and_app_ticks(&mut app, &ds, "idle");
        let idle_bar = when_status_bar_renders(&app);
        then_rendered_bar_contains(&idle_bar, " idle ");
        then_rendered_bar_excludes_spinner(&idle_bar, &app);
    }
}

#[cfg(test)]
mod preview_debounce_tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use imt_core::{Account, AccountId, Draft, Folder, FolderId, Message, MessageBody, MessageId};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Spy wrapper around `InMemoryDataSource` that records `thread_count`,
    /// `thread`, `stored_search_body`, and `messages` calls.
    #[derive(Clone)]
    struct SpyDataSource {
        inner: InMemoryDataSource,
        thread_calls: Arc<Mutex<Vec<MessageId>>>,
        stored_search_body_calls: Arc<Mutex<Vec<MessageId>>>,
        messages_calls: Arc<AtomicUsize>,
        snapshot_rev: Arc<AtomicU64>,
    }

    impl SpyDataSource {
        fn sample() -> Self {
            Self {
                inner: InMemoryDataSource::sample(),
                thread_calls: Arc::new(Mutex::new(Vec::new())),
                stored_search_body_calls: Arc::new(Mutex::new(Vec::new())),
                messages_calls: Arc::new(AtomicUsize::new(0)),
                snapshot_rev: Arc::new(AtomicU64::new(0)),
            }
        }

        fn take_thread_calls(&self) -> Vec<MessageId> {
            std::mem::take(&mut *self.thread_calls.lock().unwrap())
        }

        fn take_stored_search_body_calls(&self) -> Vec<MessageId> {
            std::mem::take(&mut *self.stored_search_body_calls.lock().unwrap())
        }

        fn take_messages_calls(&self) -> usize {
            self.messages_calls.swap(0, Ordering::SeqCst)
        }

        fn set_snapshot_revision(&self, rev: u64) {
            self.snapshot_rev.store(rev, Ordering::SeqCst);
        }
    }

    impl DataSource for SpyDataSource {
        fn accounts(&self) -> Vec<Account> { self.inner.accounts() }
        fn folders(&self, account: AccountId) -> Vec<Folder> { self.inner.folders(account) }
        fn messages(&self, folder: FolderId) -> Vec<Message> {
            self.messages_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.messages(folder)
        }
        fn snapshot_revision(&self) -> u64 {
            self.snapshot_rev.load(Ordering::SeqCst)
        }
        fn message_body(&self, message: MessageId) -> Option<MessageBody> {
            self.inner.message_body(message)
        }
        fn stored_search_body(&self, message: MessageId) -> Option<MessageBody> {
            self.stored_search_body_calls.lock().unwrap().push(message);
            self.inner.message_body(message)
        }
        fn request_body(&self, message: MessageId) { self.inner.request_body(message) }
        fn thread(&self, message: MessageId) -> Vec<Message> {
            self.thread_calls.lock().unwrap().push(message);
            self.inner.thread(message)
        }
        fn thread_count(&self, message: MessageId) -> usize {
            self.thread_calls.lock().unwrap().push(message);
            self.inner.thread_count(message)
        }
        fn save_draft(&self, draft: &Draft) -> anyhow::Result<()> { self.inner.save_draft(draft) }
        fn send(&self, draft: &Draft) -> anyhow::Result<()> { self.inner.send(draft) }
        fn mark_read(&self, message: MessageId) { self.inner.mark_read(message) }
        fn set_flagged(&self, message: MessageId, flagged: bool) {
            self.inner.set_flagged(message, flagged)
        }
        fn search(&self, query: &str) -> Vec<MessageId> { self.inner.search(query) }
    }

    fn given_app_on_message_list() -> (App, SpyDataSource) {
        let ds = SpyDataSource::sample();
        let mut app = App::new(Arc::new(ds.clone()));
        app.focus = Focus::MessageList;
        app.ui_list = ratatui::layout::Rect::new(20, 1, 50, 20);
        app.ui_reader = ratatui::layout::Rect::new(70, 1, 50, 20);
        let _ = ds.take_thread_calls();
        let _ = ds.take_stored_search_body_calls();
        (app, ds)
    }

    fn when_user_navigates_rapidly(app: &mut App, actions: &[KeyAction]) {
        for &action in actions {
            app.dispatch(action);
        }
    }

    fn when_preview_deadline_elapses(app: &mut App) {
        let deadline = app.next_deadline().expect("expected a pending preview deadline");
        app.poll_deadlines_at(deadline);
    }

    fn when_user_scrolls_list_wheel(app: &mut App, down: bool) {
        let kind = if down { MouseEventKind::ScrollDown } else { MouseEventKind::ScrollUp };
        app.handle_mouse(MouseEvent {
            kind,
            column: app.ui_list.x + 2,
            row: app.ui_list.y + 2,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn when_user_clicks_list_row(app: &mut App, row_index: usize) {
        // Row 0 in ui_list sits 1 row below top border.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: app.ui_list.x + 2,
            row: app.ui_list.y + 1 + row_index as u16,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn then_preview_is_pending_for_index(app: &App, ds: &SpyDataSource, expected_idx: usize, previous_id: MessageId) {
        assert_eq!(app.message_idx, expected_idx);
        assert!(app.next_deadline().is_some(), "expected pending preview deadline");
        assert!(ds.take_thread_calls().is_empty(), "rapid navigation must not query thread synchronously");
        assert!(ds.take_stored_search_body_calls().is_empty(), "rapid navigation must not query SQLite synchronously");
        assert_eq!(app.current_body_id, Some(previous_id), "preview body should not swap mid-scroll");
    }

    fn then_preview_settled_on_current_message(app: &App, ds: &SpyDataSource) {
        let current_id = app.current_message().expect("selected message").id;
        assert!(app.next_deadline().is_none(), "deadline should clear after preview settles");
        assert_eq!(app.current_body_id, Some(current_id));
        assert!(app.current_body.is_some());
        assert_eq!(ds.take_thread_calls(), vec![current_id]);
    }

    #[test]
    fn rapid_list_navigation_debounces_preview_until_deadline_elapses() {
        // Verifies that Down/Up/PageDown/PageUp move message_idx immediately without running
        // refresh_body synchronously, and load the final preview once the deadline elapses.
        let (mut app, ds) = given_app_on_message_list();
        let initial_id = app.messages[0].id;

        when_user_navigates_rapidly(&mut app, &[KeyAction::Down, KeyAction::Down, KeyAction::PageDown, KeyAction::Up]);
        let expected_idx = app.message_idx;
        assert!(expected_idx > 0);
        then_preview_is_pending_for_index(&app, &ds, expected_idx, initial_id);

        when_preview_deadline_elapses(&mut app);
        then_preview_settled_on_current_message(&app, &ds);
    }

    #[test]
    fn explicit_open_refreshes_preview_immediately_without_waiting_for_debounce() {
        // Verifies that pressing Enter (OpenMessage) after scrolling refreshes the reader
        // preview immediately without waiting for the debounce deadline.
        let (mut app, ds) = given_app_on_message_list();
        when_user_navigates_rapidly(&mut app, &[KeyAction::Down, KeyAction::Down]);

        app.dispatch(KeyAction::OpenMessage);
        then_preview_settled_on_current_message(&app, &ds);
    }

    #[test]
    fn mouse_wheel_on_list_debounces_preview_and_click_opens_immediately() {
        // Verifies that mouse wheel scrolling on the message list debounces preview updates,
        // while clicking a row opens and refreshes the preview immediately.
        let (mut app, ds) = given_app_on_message_list();
        let initial_id = app.messages[0].id;

        when_user_scrolls_list_wheel(&mut app, true);
        then_preview_is_pending_for_index(&app, &ds, 3, initial_id);

        when_user_clicks_list_row(&mut app, 1);
        assert_eq!(app.message_idx, 1);
        then_preview_settled_on_current_message(&app, &ds);
    }

    #[test]
    fn tick_skips_data_polling_when_snapshot_revision_is_unchanged() {
        // Verifies that App::tick() does not re-clone folder messages on idle ticks when
        // snapshot_revision() is non-zero and unchanged, and polls again once it bumps.
        // Given: an app backed by a revision-tracking DataSource at revision 1
        let (mut app, ds) = given_app_on_message_list();
        ds.set_snapshot_revision(1);
        app.tick();
        let _ = ds.take_messages_calls();

        // When: idle ticks fire without any snapshot revision change
        app.tick();
        app.tick();

        // Then: messages() was not polled
        assert_eq!(ds.take_messages_calls(), 0);

        // When: snapshot revision advances and tick fires
        ds.set_snapshot_revision(2);
        app.tick();

        // Then: messages() is polled once
        assert!(ds.take_messages_calls() >= 1);
    }
}
