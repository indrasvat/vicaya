//! Application state management.

use crate::client::DaemonStatus;
use std::path::{Path, PathBuf};
use vicaya_core::smriti::SmritiAction;
use vicaya_index::SearchResult;

/// Application mode
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppMode {
    /// Main search mode
    Search,
    /// Help overlay
    Help,
    /// Drishti (view) switcher overlay
    DrishtiSwitcher,
    /// Kriya-Suchi (action palette) overlay
    KriyaSuchi,
    /// Search within preview
    PreviewSearch,
    /// Ksetra (scope) direct input overlay
    KsetraInput,
    /// Confirmation dialog
    Confirm(Action),
}

/// Actions that require confirmation
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Quit,
    RebuildIndex,
}

/// Application state
pub struct AppState {
    /// Current mode
    pub mode: AppMode,
    /// Current Drishti (view)
    pub view: ViewKind,
    /// Current Ksetra (scope) stack
    pub ksetra: KsetraState,
    /// Ksetra direct input state
    pub ksetra_input: KsetraInputState,
    /// Search state
    pub search: SearchState,
    /// Preview state
    pub preview: PreviewState,
    /// UI state
    pub ui: UiState,
    /// Daemon status
    pub daemon_status: Option<DaemonStatus>,
    /// Whether to quit
    pub should_quit: bool,
    /// Last error message
    pub error: Option<String>,
    /// Path to print on exit (for terminal integration)
    pub print_on_exit: Option<String>,
    /// Path to open in editor after exit
    pub open_in_editor: Option<String>,
    /// Best-effort Smriti usage events queued for the worker.
    pub smriti_events: Vec<SmritiUsageEvent>,
    /// Smriti paths queued for forgetting.
    pub smriti_forget_paths: Vec<String>,
}

/// A queued Smriti usage event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmritiUsageEvent {
    pub path: String,
    pub query: String,
    pub action: SmritiAction,
}

impl AppState {
    /// Create a new application state
    pub fn new() -> Self {
        Self::with_startup_scope(None)
    }

    /// Create a new application state with an optional startup ksetra scope.
    pub fn with_startup_scope(startup_scope: Option<PathBuf>) -> Self {
        let mut ksetra = KsetraState::new();
        if let Some(scope) = startup_scope {
            ksetra.push(scope);
        }

        Self {
            mode: AppMode::Search,
            view: ViewKind::Patra,
            ksetra,
            ksetra_input: KsetraInputState::new(),
            search: SearchState::new(),
            preview: PreviewState::new(),
            ui: UiState::new(),
            daemon_status: None,
            should_quit: false,
            error: None,
            print_on_exit: None,
            open_in_editor: None,
            smriti_events: Vec::new(),
            smriti_forget_paths: Vec::new(),
        }
    }

    /// Perform a search
    pub fn clear_results(&mut self) {
        self.search.results.clear();
        self.search.selected_index = 0;
    }

    /// Check if should quit
    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Request quit
    pub fn quit(&mut self) {
        self.should_quit = true;
    }

    /// Queue a best-effort Smriti usage event.
    pub fn record_smriti_usage(&mut self, path: String, action: SmritiAction) {
        self.smriti_events.push(SmritiUsageEvent {
            path,
            query: self.search.query.clone(),
            action,
        });
    }

    /// Queue a best-effort Smriti forget request.
    pub fn forget_smriti_path(&mut self, path: String) {
        self.smriti_forget_paths.push(path);
    }

    /// Toggle help overlay
    pub fn toggle_help(&mut self) {
        self.mode = match self.mode {
            AppMode::Help => AppMode::Search,
            _ => AppMode::Help,
        };
    }

    /// Toggle drishti switcher overlay.
    pub fn toggle_drishti_switcher(&mut self) {
        self.mode = match self.mode {
            AppMode::DrishtiSwitcher => AppMode::Search,
            _ => {
                self.ui.drishti_switcher.reset();
                AppMode::DrishtiSwitcher
            }
        };
    }

    /// Toggle Kriya-Suchi (action palette) overlay.
    pub fn toggle_kriya_suchi(&mut self) {
        self.mode = match self.mode {
            AppMode::KriyaSuchi => AppMode::Search,
            _ => {
                self.ui.kriya_suchi.reset();
                AppMode::KriyaSuchi
            }
        };
    }

    /// Toggle Ksetra (scope) direct input overlay.
    pub fn toggle_ksetra_input(&mut self) {
        self.mode = match self.mode {
            AppMode::KsetraInput => AppMode::Search,
            _ => {
                self.ksetra_input.reset();
                AppMode::KsetraInput
            }
        };
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

fn previous_char_boundary(text: &str, cursor: usize) -> usize {
    if cursor == 0 {
        return 0;
    }

    let mut new_cursor = cursor - 1;
    while new_cursor > 0 && !text.is_char_boundary(new_cursor) {
        new_cursor -= 1;
    }
    new_cursor
}

fn next_char_boundary(text: &str, cursor: usize) -> usize {
    if cursor >= text.len() {
        return text.len();
    }

    let mut new_cursor = cursor + 1;
    while new_cursor < text.len() && !text.is_char_boundary(new_cursor) {
        new_cursor += 1;
    }
    new_cursor
}

/// Focus target in search mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    /// Search input is focused
    Input,
    /// Results list is focused
    Results,
    /// Preview pane is focused
    Preview,
}

/// Search state
pub struct SearchState {
    /// Current query
    pub query: String,
    /// Search results
    pub results: Vec<SearchResult>,
    /// Selected result index
    pub selected_index: usize,
    /// Whether currently searching
    pub is_searching: bool,
    /// Cursor position in query input
    pub cursor_position: usize,
    /// Current focus target
    pub focus: FocusTarget,
}

impl SearchState {
    /// Create a new search state
    pub fn new() -> Self {
        Self {
            query: String::new(),
            results: Vec::new(),
            selected_index: 0,
            is_searching: false,
            cursor_position: 0,
            focus: FocusTarget::Input,
        }
    }

    /// Toggle focus between input and results
    pub fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            FocusTarget::Input => FocusTarget::Results,
            FocusTarget::Results => FocusTarget::Input,
            FocusTarget::Preview => FocusTarget::Input,
        };
    }

    /// Check if input is focused
    pub fn is_input_focused(&self) -> bool {
        self.focus == FocusTarget::Input
    }

    /// Check if results are focused
    pub fn is_results_focused(&self) -> bool {
        self.focus == FocusTarget::Results
    }

    /// Check if preview is focused
    pub fn is_preview_focused(&self) -> bool {
        self.focus == FocusTarget::Preview
    }

    /// Update query
    pub fn set_query(&mut self, query: String) {
        self.query = query;
        self.cursor_position = self.query.len();
    }

    /// Clear query
    pub fn clear_query(&mut self) {
        self.query.clear();
        self.cursor_position = 0;
        self.results.clear();
        self.selected_index = 0;
    }

    /// Add character at cursor
    pub fn insert_char(&mut self, c: char) {
        self.query.insert(self.cursor_position, c);
        self.cursor_position += c.len_utf8();
    }

    /// Insert a whole paste at the current byte boundary.
    pub fn insert_text(&mut self, text: &str) {
        self.query.insert_str(self.cursor_position, text);
        self.cursor_position += text.len();
    }

    /// Remove character before cursor
    pub fn delete_char(&mut self) {
        if self.cursor_position > 0 {
            let new_cursor = previous_char_boundary(&self.query, self.cursor_position);
            self.query.remove(new_cursor);
            self.cursor_position = new_cursor;
        }
    }

    /// Move cursor left
    pub fn move_cursor_left(&mut self) {
        if self.cursor_position > 0 {
            self.cursor_position = previous_char_boundary(&self.query, self.cursor_position);
        }
    }

    /// Move cursor right
    pub fn move_cursor_right(&mut self) {
        if self.cursor_position < self.query.len() {
            self.cursor_position = next_char_boundary(&self.query, self.cursor_position);
        }
    }

    /// Move selection up
    pub fn select_previous(&mut self) {
        if self.selected_index > 0 {
            self.selected_index -= 1;
        }
    }

    /// Move selection down
    pub fn select_next(&mut self) {
        if self.selected_index < self.results.len().saturating_sub(1) {
            self.selected_index += 1;
        }
    }

    /// Jump to top
    pub fn select_first(&mut self) {
        self.selected_index = 0;
    }

    /// Jump to bottom
    pub fn select_last(&mut self) {
        self.selected_index = self.results.len().saturating_sub(1);
    }

    /// Get selected result
    pub fn selected_result(&self) -> Option<&SearchResult> {
        self.results.get(self.selected_index)
    }

    /// Update results
    pub fn set_results(&mut self, results: Vec<SearchResult>) {
        self.results = results;
        // Reset selection if out of bounds
        self.clamp_selection();
    }

    /// Clamp selection to available results.
    pub fn clamp_selection(&mut self) {
        if self.selected_index >= self.results.len() {
            self.selected_index = self.results.len().saturating_sub(1);
        }
    }
}

impl Default for SearchState {
    fn default() -> Self {
        Self::new()
    }
}

/// UI state
pub struct UiState {
    /// Scroll offset for results list
    pub scroll_offset: usize,
    /// Viewport height
    pub viewport_height: usize,
    /// Viewport height for preview content (in lines, excluding borders)
    pub preview_viewport_height: usize,
    /// Varga (grouping) mode
    pub grouping: GroupingMode,
    /// Drishti switcher state
    pub drishti_switcher: DrishtiSwitcherState,
    /// Kriya-Suchi (action palette) state
    pub kriya_suchi: KriyaSuchiState,
}

impl UiState {
    /// Create a new UI state
    pub fn new() -> Self {
        Self {
            scroll_offset: 0,
            viewport_height: 0,
            preview_viewport_height: 0,
            grouping: GroupingMode::None,
            drishti_switcher: DrishtiSwitcherState::new(),
            kriya_suchi: KriyaSuchiState::new(),
        }
    }

    /// Update scroll offset to keep selection visible
    pub fn update_scroll(&mut self, selected_row: usize, total_rows: usize) {
        let total_rows = total_rows.max(1);
        let selected_row = selected_row.min(total_rows.saturating_sub(1));

        // Ensure selected item is visible
        if selected_row < self.scroll_offset {
            self.scroll_offset = selected_row;
        } else if selected_row >= self.scroll_offset + self.viewport_height {
            self.scroll_offset = selected_row.saturating_sub(self.viewport_height - 1);
        }

        self.scroll_offset = self.scroll_offset.min(total_rows.saturating_sub(1));
    }
}

impl Default for UiState {
    fn default() -> Self {
        Self::new()
    }
}

/// Drishti (view) in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    /// `Patra` — Files
    Patra,
    /// `Sthana` — Directories
    Sthana,
    /// `Smriti` — Recent / history
    Smriti,
    /// `Navatama` — Recently modified
    Navatama,
    /// `Brihat` — Large files
    Brihat,
    /// `Antarvicaya` — Content (grep)
    Antarvicaya,
    /// `Sanketa` — Symbols
    Sanketa,
    /// `Itihasa` — Git
    Itihasa,
    /// `Parivartana` — Changed since…
    Parivartana,
    /// `Sambandha` — Related
    Sambandha,
    /// `Ankita` — Pinned
    Ankita,
}

/// Varga (grouping) mode for the results list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupingMode {
    None,
    Directory,
    Extension,
}

impl GroupingMode {
    pub fn label(self) -> &'static str {
        match self {
            GroupingMode::None => "none",
            GroupingMode::Directory => "dir",
            GroupingMode::Extension => "ext",
        }
    }

    pub fn next(self) -> Self {
        match self {
            GroupingMode::None => GroupingMode::Directory,
            GroupingMode::Directory => GroupingMode::Extension,
            GroupingMode::Extension => GroupingMode::None,
        }
    }
}

impl ViewKind {
    pub const ALL: &'static [ViewKind] = &[
        ViewKind::Patra,
        ViewKind::Sthana,
        ViewKind::Smriti,
        ViewKind::Navatama,
        ViewKind::Brihat,
        ViewKind::Antarvicaya,
        ViewKind::Sanketa,
        ViewKind::Itihasa,
        ViewKind::Parivartana,
        ViewKind::Sambandha,
        ViewKind::Ankita,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ViewKind::Patra => "Patra",
            ViewKind::Sthana => "Sthana",
            ViewKind::Smriti => "Smriti",
            ViewKind::Navatama => "Navatama",
            ViewKind::Brihat => "Brihat",
            ViewKind::Antarvicaya => "Antarvicaya",
            ViewKind::Sanketa => "Sanketa",
            ViewKind::Itihasa => "Itihasa",
            ViewKind::Parivartana => "Parivartana",
            ViewKind::Sambandha => "Sambandha",
            ViewKind::Ankita => "Ankita",
        }
    }

    pub fn english_hint(self) -> &'static str {
        match self {
            ViewKind::Patra => "Files",
            ViewKind::Sthana => "Directories",
            ViewKind::Smriti => "Recent",
            ViewKind::Navatama => "Modified",
            ViewKind::Brihat => "Large",
            ViewKind::Antarvicaya => "Content",
            ViewKind::Sanketa => "Symbols",
            ViewKind::Itihasa => "Git",
            ViewKind::Parivartana => "Changed",
            ViewKind::Sambandha => "Related",
            ViewKind::Ankita => "Pinned",
        }
    }

    pub fn is_enabled(self) -> bool {
        matches!(
            self,
            ViewKind::Patra | ViewKind::Sthana | ViewKind::Smriti | ViewKind::Antarvicaya
        )
    }
}

/// Ksetra (scope) state with stack-based navigation.
#[derive(Debug, Clone, Default)]
pub struct KsetraState {
    stack: Vec<PathBuf>,
}

impl KsetraState {
    pub fn new() -> Self {
        Self { stack: Vec::new() }
    }

    pub fn current(&self) -> Option<&PathBuf> {
        self.stack.last()
    }

    pub fn depth(&self) -> usize {
        self.stack.len()
    }

    pub fn is_global(&self) -> bool {
        self.stack.is_empty()
    }

    pub fn push(&mut self, path: PathBuf) {
        // Don't push if same as current top (prevents rapid Enter key duplicates)
        if self.current() == Some(&path) {
            return;
        }
        // Don't push if path already exists anywhere in stack
        if self.stack.iter().any(|p| p == &path) {
            return;
        }
        self.stack.push(path);
    }

    pub fn pop(&mut self) -> Option<PathBuf> {
        self.stack.pop()
    }

    pub fn breadcrumbs(&self) -> String {
        if self.stack.is_empty() {
            return "global".to_string();
        }

        let mut parts: Vec<String> = Vec::with_capacity(self.stack.len());
        for (idx, p) in self.stack.iter().enumerate() {
            if idx == 0 {
                parts.push(pretty_path(p));
                continue;
            }

            if let Some(prev) = self.stack.get(idx.saturating_sub(1)) {
                if p.starts_with(prev) {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        parts.push(name.to_string());
                        continue;
                    }
                }
            }

            parts.push(pretty_path(p));
        }

        parts.join(" ▸ ")
    }

    /// Returns breadcrumbs truncated to fit within `max_width` characters.
    /// Truncates from the left (preserving recent context) with "…" prefix.
    /// Always preserves at least the last 2 segments when truncating.
    pub fn breadcrumbs_truncated(&self, max_width: usize) -> String {
        let full = self.breadcrumbs();
        if full.len() <= max_width || max_width < 10 {
            return full;
        }

        // Split into segments
        let parts: Vec<&str> = full.split(" ▸ ").collect();
        if parts.len() <= 2 {
            // Can't truncate segments, truncate the string itself
            let ellipsis = "…";
            let ellipsis_chars = ellipsis.chars().count();
            let available = max_width.saturating_sub(ellipsis_chars);
            if full.chars().count() > available {
                let tail = take_last_n_chars(&full, available);
                return format!("{}{}", ellipsis, tail);
            }
            return full;
        }

        // Try progressively removing segments from the front
        let separator = " ▸ ";
        let ellipsis = "…";

        for skip in 1..parts.len().saturating_sub(1) {
            let remaining: Vec<&str> = parts[skip..].to_vec();
            let joined = remaining.join(separator);
            let truncated = format!("{}{}", ellipsis, joined);

            if truncated.len() <= max_width {
                return truncated;
            }
        }

        // If still too long, show only the last segment with ellipsis
        let last = parts.last().unwrap_or(&"");
        let truncated = format!("{}{}", ellipsis, last);
        if truncated.len() <= max_width {
            return truncated;
        }

        // Absolute fallback: truncate the last segment itself
        let ellipsis_chars = ellipsis.chars().count();
        let available = max_width.saturating_sub(ellipsis_chars);
        if last.chars().count() > available {
            let tail = take_last_n_chars(last, available);
            format!("{}{}", ellipsis, tail)
        } else {
            truncated
        }
    }
}

/// Returns the last `n` characters of a string, handling UTF-8 safely.
fn take_last_n_chars(s: &str, n: usize) -> &str {
    let char_count = s.chars().count();
    if n >= char_count {
        return s;
    }
    let skip = char_count - n;
    // Find the byte index where the last n characters start
    s.char_indices()
        .nth(skip)
        .map(|(idx, _)| &s[idx..])
        .unwrap_or(s)
}

fn pretty_path(path: &Path) -> String {
    let Ok(home) = std::env::var("HOME") else {
        return path.display().to_string();
    };

    let home = PathBuf::from(home);
    if path.starts_with(&home) {
        if let Ok(rest) = path.strip_prefix(&home) {
            let rest = rest.display().to_string();
            if rest.is_empty() {
                return "~".to_string();
            }
            return format!("~/{rest}");
        }
    }

    path.display().to_string()
}

/// Parsed query into a daemon search term + Niyama filters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedQuery {
    pub term: String,
    pub niyamas: Vec<Niyama>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NiyamaType {
    File,
    Dir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Lt,
    Lte,
    Gt,
    Gte,
    Eq,
}

impl CmpOp {
    pub fn matches_i64(self, left: i64, right: i64) -> bool {
        match self {
            CmpOp::Lt => left < right,
            CmpOp::Lte => left <= right,
            CmpOp::Gt => left > right,
            CmpOp::Gte => left >= right,
            CmpOp::Eq => left == right,
        }
    }

    pub fn matches_u64(self, left: u64, right: u64) -> bool {
        match self {
            CmpOp::Lt => left < right,
            CmpOp::Lte => left <= right,
            CmpOp::Gt => left > right,
            CmpOp::Gte => left >= right,
            CmpOp::Eq => left == right,
        }
    }

    pub fn invert(self) -> Self {
        match self {
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Lte => CmpOp::Gte,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Gte => CmpOp::Lte,
            CmpOp::Eq => CmpOp::Eq,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmpI64 {
    pub op: CmpOp,
    pub value: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmpU64 {
    pub op: CmpOp,
    pub value: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Niyama {
    Type { kind: NiyamaType, raw: String },
    Ext { exts: Vec<String>, raw: String },
    Path { needle: String, raw: String },
    Mtime { cmp: CmpI64, raw: String },
    Size { cmp: CmpU64, raw: String },
}

impl Niyama {
    pub fn raw(&self) -> &str {
        match self {
            Niyama::Type { raw, .. }
            | Niyama::Ext { raw, .. }
            | Niyama::Path { raw, .. }
            | Niyama::Mtime { raw, .. }
            | Niyama::Size { raw, .. } => raw,
        }
    }
}

pub fn parse_query(raw: &str) -> ParsedQuery {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut term_tokens: Vec<&str> = Vec::new();

    let mut type_filter: Option<NiyamaType> = None;
    let mut exts: Vec<String> = Vec::new();
    let mut path_filters: Vec<Niyama> = Vec::new();
    let mut mtime: Option<CmpI64> = None;
    let mut mtime_raw: Option<String> = None;
    let mut size: Option<CmpU64> = None;
    let mut size_raw: Option<String> = None;

    for token in raw.split_whitespace() {
        if let Some(value) = token.strip_prefix("type:") {
            if let Some(kind) = parse_type(value) {
                type_filter = Some(kind);
                continue;
            }
        }

        if let Some(value) = token.strip_prefix("ext:") {
            let mut parsed = parse_exts(value);
            if !parsed.is_empty() {
                exts.append(&mut parsed);
                continue;
            }
        }

        if let Some(value) = token.strip_prefix("path:") {
            if !value.is_empty() {
                path_filters.push(Niyama::Path {
                    needle: value.to_lowercase(),
                    raw: token.to_string(),
                });
                continue;
            }
        }

        if let Some(value) = token.strip_prefix("mtime:") {
            if let Some(cmp) = parse_mtime_expr(value, now) {
                mtime = Some(cmp);
                mtime_raw = Some(token.to_string());
                continue;
            }
        }

        if let Some(value) = token.strip_prefix("size:") {
            if let Some(cmp) = parse_size_expr(value) {
                size = Some(cmp);
                size_raw = Some(token.to_string());
                continue;
            }
        }

        term_tokens.push(token);
    }

    exts.sort();
    exts.dedup();

    let mut niyamas: Vec<Niyama> = Vec::new();
    if let Some(kind) = type_filter {
        niyamas.push(Niyama::Type {
            kind,
            raw: format!(
                "type:{}",
                match kind {
                    NiyamaType::File => "file",
                    NiyamaType::Dir => "dir",
                }
            ),
        });
    }

    if !exts.is_empty() {
        niyamas.push(Niyama::Ext {
            raw: format!("ext:{}", exts.join(",")),
            exts,
        });
    }

    niyamas.extend(path_filters);

    if let (Some(cmp), Some(raw)) = (mtime, mtime_raw) {
        niyamas.push(Niyama::Mtime { cmp, raw });
    }

    if let (Some(cmp), Some(raw)) = (size, size_raw) {
        niyamas.push(Niyama::Size { cmp, raw });
    }

    ParsedQuery {
        term: term_tokens.join(" "),
        niyamas,
    }
}

fn parse_type(value: &str) -> Option<NiyamaType> {
    match value.trim().to_lowercase().as_str() {
        "file" | "f" => Some(NiyamaType::File),
        "dir" | "d" | "directory" => Some(NiyamaType::Dir),
        _ => None,
    }
}

fn parse_exts(value: &str) -> Vec<String> {
    value
        .split(',')
        .filter_map(|ext| {
            let ext = ext.trim().trim_start_matches('.').to_lowercase();
            if ext.is_empty() {
                None
            } else {
                Some(ext)
            }
        })
        .collect()
}

fn parse_op_and_value(input: &str) -> Option<(CmpOp, &str)> {
    let s = input.trim();
    if let Some(rest) = s.strip_prefix(">=") {
        return Some((CmpOp::Gte, rest));
    }
    if let Some(rest) = s.strip_prefix("<=") {
        return Some((CmpOp::Lte, rest));
    }
    if let Some(rest) = s.strip_prefix('>') {
        return Some((CmpOp::Gt, rest));
    }
    if let Some(rest) = s.strip_prefix('<') {
        return Some((CmpOp::Lt, rest));
    }
    if let Some(rest) = s.strip_prefix('=') {
        return Some((CmpOp::Eq, rest));
    }
    None
}

fn parse_size_expr(input: &str) -> Option<CmpU64> {
    let (op, value) = parse_op_and_value(input)?;
    let value = value.trim().to_lowercase();
    let (num_str, unit) = value
        .trim()
        .chars()
        .position(|c| !c.is_ascii_digit())
        .map(|idx| (&value[..idx], &value[idx..]))
        .unwrap_or((value.as_str(), ""));

    let n: u64 = num_str.parse().ok()?;
    let multiplier: u64 = match unit {
        "" | "b" => 1,
        "k" | "kb" => 1024,
        "m" | "mb" => 1024 * 1024,
        "g" | "gb" => 1024 * 1024 * 1024,
        "t" | "tb" => 1024 * 1024 * 1024 * 1024,
        _ => return None,
    };

    Some(CmpU64 {
        op,
        value: n.saturating_mul(multiplier),
    })
}

fn parse_mtime_expr(input: &str, now: i64) -> Option<CmpI64> {
    use chrono::{Local, NaiveDate, TimeZone};

    let (op, value) = parse_op_and_value(input)?;
    let value = value.trim();

    if let Some((n, unit)) = parse_duration(value) {
        let seconds = match unit {
            's' => n,
            'm' => n * 60,
            'h' => n * 60 * 60,
            'd' => n * 60 * 60 * 24,
            'w' => n * 60 * 60 * 24 * 7,
            _ => return None,
        };

        let threshold = now.saturating_sub(seconds);
        return Some(CmpI64 {
            op: op.invert(),
            value: threshold,
        });
    }

    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0)?;
        let timestamp = match Local.from_local_datetime(&naive) {
            chrono::LocalResult::Single(dt) => dt.timestamp(),
            chrono::LocalResult::Ambiguous(dt, _) => dt.timestamp(),
            chrono::LocalResult::None => {
                chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(naive, chrono::Utc)
                    .timestamp()
            }
        };

        return Some(CmpI64 {
            op,
            value: timestamp,
        });
    }

    None
}

fn parse_duration(input: &str) -> Option<(i64, char)> {
    let s = input.trim().to_lowercase();
    let mut chars = s.chars();
    let unit = chars.next_back()?;
    let number = chars.as_str().parse::<i64>().ok()?;
    Some((number, unit))
}

/// State for the Drishti switcher overlay.
pub struct DrishtiSwitcherState {
    pub selected_index: usize,
    pub filter: String,
}

impl DrishtiSwitcherState {
    pub fn new() -> Self {
        Self {
            selected_index: 0,
            filter: String::new(),
        }
    }

    pub fn reset(&mut self) {
        self.selected_index = 0;
        self.filter.clear();
    }

    pub fn filter_query(&self) -> &str {
        self.filter.as_str()
    }

    pub fn push_filter_char(&mut self, c: char) {
        self.filter.push(c);
        self.selected_index = 0;
    }

    pub fn pop_filter_char(&mut self) {
        let _ = self.filter.pop();
        self.selected_index = 0;
    }

    pub fn matching_views(&self) -> Vec<ViewKind> {
        let needle = self.filter.trim().to_lowercase();
        if needle.is_empty() {
            return ViewKind::ALL.to_vec();
        }

        ViewKind::ALL
            .iter()
            .copied()
            .filter(|view| {
                matches_view_filter(view.label(), &needle)
                    || matches_view_filter(view.english_hint(), &needle)
            })
            .collect()
    }

    pub fn selected_view(&self) -> Option<ViewKind> {
        let views = self.matching_views();
        views.get(self.selected_index).copied()
    }

    pub fn select_next(&mut self) {
        let views = self.matching_views();
        if views.is_empty() {
            self.selected_index = 0;
            return;
        }
        self.selected_index = (self.selected_index + 1) % views.len();
    }

    pub fn select_previous(&mut self) {
        let views = self.matching_views();
        if views.is_empty() {
            self.selected_index = 0;
            return;
        }
        self.selected_index = if self.selected_index == 0 {
            views.len().saturating_sub(1)
        } else {
            self.selected_index - 1
        };
    }
}

fn matches_view_filter(value: &str, needle: &str) -> bool {
    let value = value.to_lowercase();
    value.contains(needle) || is_subsequence(needle, &value)
}

fn is_subsequence(needle: &str, value: &str) -> bool {
    let mut chars = value.chars();
    needle
        .chars()
        .all(|needle_char| chars.by_ref().any(|value_char| value_char == needle_char))
}

impl Default for DrishtiSwitcherState {
    fn default() -> Self {
        Self::new()
    }
}

/// State for the Kriya-Suchi (action palette) overlay.
pub struct KriyaSuchiState {
    pub selected_index: usize,
    pub filter: String,
}

impl KriyaSuchiState {
    pub fn new() -> Self {
        Self {
            selected_index: 0,
            filter: String::new(),
        }
    }

    pub fn reset(&mut self) {
        self.selected_index = 0;
        self.filter.clear();
    }

    pub fn filter_query(&self) -> &str {
        self.filter.as_str()
    }

    pub fn push_filter_char(&mut self, c: char) {
        self.filter.push(c);
        self.selected_index = 0;
    }

    pub fn pop_filter_char(&mut self) {
        let _ = self.filter.pop();
        self.selected_index = 0;
    }

    pub fn select_next(&mut self, len: usize) {
        if len == 0 {
            self.selected_index = 0;
            return;
        }
        self.selected_index = (self.selected_index + 1) % len;
    }

    pub fn select_previous(&mut self, len: usize) {
        if len == 0 {
            self.selected_index = 0;
            return;
        }
        self.selected_index = if self.selected_index == 0 {
            len.saturating_sub(1)
        } else {
            self.selected_index - 1
        };
    }
}

impl Default for KriyaSuchiState {
    fn default() -> Self {
        Self::new()
    }
}

/// State for the ksetra (scope) direct input overlay
pub struct KsetraInputState {
    /// The path being typed
    pub input: String,
    /// Cursor position within input
    pub cursor: usize,
    /// Directory completions matching current input
    pub completions: Vec<String>,
    /// Currently selected completion index
    pub selected_completion: usize,
    /// Error message (e.g., "Directory not found")
    pub error: Option<String>,
}

impl KsetraInputState {
    pub fn new() -> Self {
        Self {
            input: String::new(),
            cursor: 0,
            completions: Vec::new(),
            selected_completion: 0,
            error: None,
        }
    }

    pub fn reset(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.completions.clear();
        self.selected_completion = 0;
        self.error = None;
    }

    /// Expand `~/` to home directory path
    pub fn expand_path(&self) -> PathBuf {
        let input = self.input.trim();
        if let Some(rest) = input.strip_prefix("~/") {
            if let Ok(home) = std::env::var("HOME") {
                return PathBuf::from(home).join(rest);
            }
        }
        PathBuf::from(input)
    }

    /// Get display version of path (with ~ for home)
    pub fn display_path(path: &Path) -> String {
        if let Ok(home) = std::env::var("HOME") {
            let home_path = PathBuf::from(&home);
            if path.starts_with(&home_path) {
                if let Ok(rest) = path.strip_prefix(&home_path) {
                    let rest_str = rest.display().to_string();
                    if rest_str.is_empty() {
                        return "~".to_string();
                    }
                    return format!("~/{}", rest_str);
                }
            }
        }
        path.display().to_string()
    }

    pub fn push_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.error = None;
    }

    pub fn pop_char(&mut self) {
        if self.cursor > 0 {
            let new_cursor = previous_char_boundary(&self.input, self.cursor);
            self.input.remove(new_cursor);
            self.cursor = new_cursor;
            self.error = None;
        }
    }

    pub fn delete_char(&mut self) {
        if self.cursor < self.input.len() {
            self.input.remove(self.cursor);
            self.error = None;
        }
    }

    pub fn move_cursor_left(&mut self) {
        if self.cursor > 0 {
            self.cursor = previous_char_boundary(&self.input, self.cursor);
        }
    }

    pub fn move_cursor_right(&mut self) {
        if self.cursor < self.input.len() {
            self.cursor = next_char_boundary(&self.input, self.cursor);
        }
    }

    pub fn move_cursor_start(&mut self) {
        self.cursor = 0;
    }

    pub fn move_cursor_end(&mut self) {
        self.cursor = self.input.len();
    }

    /// Select next completion (wraps around)
    pub fn select_next_completion(&mut self) {
        if !self.completions.is_empty() {
            self.selected_completion = (self.selected_completion + 1) % self.completions.len();
        }
    }

    /// Select previous completion (wraps around)
    pub fn select_previous_completion(&mut self) {
        if !self.completions.is_empty() {
            self.selected_completion = if self.selected_completion == 0 {
                self.completions.len().saturating_sub(1)
            } else {
                self.selected_completion - 1
            };
        }
    }

    /// Apply the currently selected completion to input
    pub fn apply_completion(&mut self) {
        if let Some(completion) = self.completions.get(self.selected_completion) {
            self.input = completion.clone();
            self.cursor = self.input.len();
            self.completions.clear();
            self.selected_completion = 0;
        }
    }

    /// Set completions from search results
    pub fn set_completions(&mut self, paths: Vec<String>) {
        self.completions = paths;
        self.selected_completion = 0;
    }
}

impl Default for KsetraInputState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TextKind {
    #[default]
    Normal,
    Meta,
    Error,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TextStyle {
    pub kind: TextKind,
    pub fg: Option<(u8, u8, u8)>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Debug, Clone)]
pub struct StyledSegment {
    pub text: String,
    pub style: TextStyle,
}

pub type StyledLine = Vec<StyledSegment>;

pub fn compute_content_line_numbers(lines: &[StyledLine]) -> Vec<Option<usize>> {
    let mut next = 0usize;
    lines
        .iter()
        .map(|line| {
            let is_meta =
                !line.is_empty() && line.iter().all(|seg| seg.style.kind == TextKind::Meta);
            let is_error = line.iter().any(|seg| seg.style.kind == TextKind::Error);

            if is_meta || is_error {
                None
            } else {
                next += 1;
                Some(next)
            }
        })
        .collect()
}

/// Preview state for the selected item.
pub struct PreviewState {
    pub is_visible: bool,
    pub is_loading: bool,
    pub truncated: bool,
    pub path: Option<String>,
    pub title: String,
    pub lines: Vec<StyledLine>,
    pub content_line_numbers: Vec<Option<usize>>,
    pub scroll: u16,
    pub show_line_numbers: bool,
    pub search_query: String,
    pub search_input: String,
    pub search_cursor: usize,
}

impl PreviewState {
    pub fn new() -> Self {
        Self {
            is_visible: true,
            is_loading: false,
            truncated: false,
            path: None,
            title: String::new(),
            lines: Vec::new(),
            content_line_numbers: Vec::new(),
            scroll: 0,
            show_line_numbers: false,
            search_query: String::new(),
            search_input: String::new(),
            search_cursor: 0,
        }
    }

    pub fn clear(&mut self) {
        self.is_loading = false;
        self.truncated = false;
        self.path = None;
        self.title.clear();
        self.lines.clear();
        self.content_line_numbers.clear();
        self.scroll = 0;
    }

    pub fn toggle(&mut self) {
        self.is_visible = !self.is_visible;
    }

    pub fn toggle_line_numbers(&mut self) {
        self.show_line_numbers = !self.show_line_numbers;
    }

    pub fn start_search(&mut self) {
        self.search_input = self.search_query.clone();
        self.search_cursor = self.search_input.len();
    }

    pub fn cancel_search(&mut self) {
        self.search_input = self.search_query.clone();
        self.search_cursor = self.search_input.len();
    }

    pub fn apply_search(&mut self) {
        self.search_query = self.search_input.trim().to_string();
        self.search_cursor = self.search_input.len();
    }

    pub fn clear_search(&mut self) {
        self.search_query.clear();
        self.search_input.clear();
        self.search_cursor = 0;
    }

    pub fn insert_search_char(&mut self, c: char) {
        self.search_input.insert(self.search_cursor, c);
        self.search_cursor += c.len_utf8();
    }

    pub fn delete_search_char(&mut self) {
        if self.search_cursor == 0 {
            return;
        }
        let new_cursor = previous_char_boundary(&self.search_input, self.search_cursor);
        self.search_input.remove(new_cursor);
        self.search_cursor = new_cursor;
    }

    pub fn move_search_cursor_left(&mut self) {
        if self.search_cursor > 0 {
            self.search_cursor = previous_char_boundary(&self.search_input, self.search_cursor);
        }
    }

    pub fn move_search_cursor_right(&mut self) {
        if self.search_cursor < self.search_input.len() {
            self.search_cursor = next_char_boundary(&self.search_input, self.search_cursor);
        }
    }
}

impl Default for PreviewState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_query_extracts_term_and_filters() {
        let parsed = parse_query("foo ext:rs,md type:file path:src/");
        assert_eq!(parsed.term, "foo");
        assert_eq!(parsed.niyamas.len(), 3);
        assert!(matches!(
            parsed.niyamas[0],
            Niyama::Type {
                kind: NiyamaType::File,
                ..
            }
        ));
        assert!(matches!(parsed.niyamas[1], Niyama::Ext { .. }));
        assert!(matches!(parsed.niyamas[2], Niyama::Path { .. }));
    }

    #[test]
    fn parse_size_expr_parses_units() {
        let cmp = parse_size_expr(">10mb").unwrap();
        assert_eq!(cmp.op, CmpOp::Gt);
        assert_eq!(cmp.value, 10 * 1024 * 1024);
    }

    #[test]
    fn parse_mtime_expr_inverts_relative_age() {
        let cmp = parse_mtime_expr("<7d", 1000).unwrap();
        assert_eq!(cmp.op, CmpOp::Gt);
        assert_eq!(cmp.value, 1000 - 7 * 60 * 60 * 24);
    }

    #[test]
    fn ksetra_breadcrumbs_show_stack() {
        let mut ksetra = KsetraState::new();
        assert_eq!(ksetra.breadcrumbs(), "global");
        ksetra.push(PathBuf::from("/tmp/project"));
        ksetra.push(PathBuf::from("/tmp/project/src"));
        assert_eq!(ksetra.breadcrumbs(), "/tmp/project ▸ src");
    }

    #[test]
    fn app_state_applies_startup_scope_to_ksetra() {
        let app = AppState::with_startup_scope(Some(PathBuf::from("/tmp/project")));
        assert_eq!(app.ksetra.current(), Some(&PathBuf::from("/tmp/project")));
        assert_eq!(app.ksetra.breadcrumbs(), "/tmp/project");
    }

    #[test]
    fn compute_content_line_numbers_skips_meta() {
        let lines = vec![
            vec![StyledSegment {
                text: "meta".to_string(),
                style: TextStyle {
                    kind: TextKind::Meta,
                    ..Default::default()
                },
            }],
            vec![StyledSegment {
                text: "".to_string(),
                style: TextStyle {
                    kind: TextKind::Meta,
                    ..Default::default()
                },
            }],
            vec![StyledSegment {
                text: "a".to_string(),
                style: TextStyle::default(),
            }],
            vec![StyledSegment {
                text: "b".to_string(),
                style: TextStyle::default(),
            }],
        ];

        let nums = compute_content_line_numbers(&lines);
        assert_eq!(nums, vec![None, None, Some(1), Some(2)]);
    }

    #[test]
    fn ksetra_push_deduplicates_same_path() {
        let mut ksetra = KsetraState::new();
        ksetra.push(PathBuf::from("/tmp/foo"));
        ksetra.push(PathBuf::from("/tmp/foo")); // Should not add duplicate
        assert_eq!(ksetra.depth(), 1);
    }

    #[test]
    fn ksetra_push_deduplicates_existing_in_stack() {
        let mut ksetra = KsetraState::new();
        ksetra.push(PathBuf::from("/tmp/foo"));
        ksetra.push(PathBuf::from("/tmp/bar"));
        ksetra.push(PathBuf::from("/tmp/foo")); // Already in stack, should not add
        assert_eq!(ksetra.depth(), 2);
    }

    #[test]
    fn breadcrumbs_truncated_preserves_tail() {
        let mut ksetra = KsetraState::new();
        ksetra.push(PathBuf::from("/very/long/path/to/some/deep"));
        ksetra.push(PathBuf::from("/very/long/path/to/some/deep/directory"));
        ksetra.push(PathBuf::from(
            "/very/long/path/to/some/deep/directory/subdir",
        ));

        let truncated = ksetra.breadcrumbs_truncated(30);
        assert!(
            truncated.starts_with("…"),
            "should start with ellipsis: {}",
            truncated
        );
        assert!(
            truncated.contains("subdir"),
            "should contain last segment: {}",
            truncated
        );
    }

    #[test]
    fn breadcrumbs_truncated_returns_full_when_short() {
        let mut ksetra = KsetraState::new();
        ksetra.push(PathBuf::from("/tmp"));
        assert_eq!(ksetra.breadcrumbs_truncated(100), "/tmp");
    }

    #[test]
    fn ksetra_input_expand_path_expands_tilde() {
        let mut input = KsetraInputState::new();
        input.input = "~/test".to_string();
        let expanded = input.expand_path();

        if let Ok(home) = std::env::var("HOME") {
            assert_eq!(expanded, PathBuf::from(home).join("test"));
        }
    }

    #[test]
    fn ksetra_input_display_path_contracts_home() {
        if let Ok(home) = std::env::var("HOME") {
            let path = PathBuf::from(&home).join("foo/bar");
            let display = KsetraInputState::display_path(&path);
            assert_eq!(display, "~/foo/bar");
        }
    }

    #[test]
    fn breadcrumbs_truncated_handles_multibyte_utf8() {
        let mut ksetra = KsetraState::new();
        // Craft a path where byte-based truncation will land mid-character.
        // The function requires max_width >= 10 to attempt truncation.
        //
        // Path: "/Users/tést/path" where é is 2 bytes (C3 A9)
        // Total: 16 bytes, 15 chars
        //
        // With max_width=12, ellipsis="…" (3 bytes), available = 12 - 3 = 9
        // Slice start = 16 - 9 = 7, which lands inside 'é' - PANIC!
        // (bytes 0-6 = "/Users/", byte 7 = first byte of 't', wait let me recalc)
        //
        // Actually: "/Users/tést/path"
        // Bytes: / U s e r s / t [C3 A9] s t / p a t h
        //        0 1 2 3 4 5 6 7  8  9  10 11 12 13 14 15 16 (17 bytes)
        // To hit mid-char, we need slice to start at byte 9 (inside é)
        // available = 17 - 9 = 8, so max_width = 8 + 3 = 11
        ksetra.push(PathBuf::from("/Users/tést/path"));

        // max_width=11: available=8, slice starts at byte 9 (mid 'é') - should panic
        // This tests the first truncation path (parts.len() <= 2)
        let truncated = ksetra.breadcrumbs_truncated(11);
        assert!(truncated.starts_with("…") || !truncated.is_empty());
    }

    #[test]
    fn breadcrumbs_truncated_fallback_handles_multibyte_utf8() {
        // Test the fallback path (line 564-566) where even the last segment needs truncation.
        // Requires: parts.len() > 2 AND last segment too long AND multi-byte char positioned
        // so byte-based slicing would land mid-character.
        let mut ksetra = KsetraState::new();
        ksetra.push(PathBuf::from("/a"));
        ksetra.push(PathBuf::from("/b"));
        // "/néfghijklm" = 11 chars, 12 bytes, é spans bytes 2-3
        // With max_width=10: available=9, byte-slice would start at byte 3 (inside é)
        ksetra.push(PathBuf::from("/néfghijklm"));

        // Should not panic, should produce valid UTF-8
        let truncated = ksetra.breadcrumbs_truncated(10);
        assert!(truncated.starts_with("…"), "got: {}", truncated);
    }

    #[test]
    fn search_state_handles_utf8_cursor_movement_and_delete() {
        let mut state = SearchState::new();
        state.insert_char('é');
        state.insert_char('a');

        assert_eq!(state.query, "éa");
        assert_eq!(state.cursor_position, "éa".len());

        state.move_cursor_left();
        assert_eq!(state.cursor_position, 'é'.len_utf8());

        state.move_cursor_left();
        assert_eq!(state.cursor_position, 0);

        state.move_cursor_right();
        assert_eq!(state.cursor_position, 'é'.len_utf8());

        state.delete_char();
        assert_eq!(state.query, "a");
        assert_eq!(state.cursor_position, 0);
    }

    #[test]
    fn search_state_inserts_utf8_at_existing_cursor() {
        let mut state = SearchState::new();
        state.set_query("ab".to_string());
        state.move_cursor_left();
        state.insert_char('é');

        assert_eq!(state.query, "aéb");
        assert_eq!(state.cursor_position, "aé".len());
    }

    #[test]
    fn preview_search_handles_utf8_cursor_movement_and_delete() {
        let mut preview = PreviewState::new();
        preview.start_search();
        preview.insert_search_char('é');
        preview.insert_search_char('a');

        assert_eq!(preview.search_input, "éa");
        assert_eq!(preview.search_cursor, "éa".len());

        preview.move_search_cursor_left();
        assert_eq!(preview.search_cursor, 'é'.len_utf8());

        preview.move_search_cursor_left();
        assert_eq!(preview.search_cursor, 0);

        preview.move_search_cursor_right();
        assert_eq!(preview.search_cursor, 'é'.len_utf8());

        preview.delete_search_char();
        assert_eq!(preview.search_input, "a");
        assert_eq!(preview.search_cursor, 0);
    }

    #[test]
    fn ui_scroll_keeps_selection_visible_and_clamped() {
        let mut ui = UiState::new();
        ui.viewport_height = 3;

        ui.update_scroll(0, 10);
        assert_eq!(ui.scroll_offset, 0);
        ui.update_scroll(4, 10);
        assert_eq!(ui.scroll_offset, 2);
        ui.update_scroll(1, 10);
        assert_eq!(ui.scroll_offset, 1);
        ui.update_scroll(99, 5);
        assert_eq!(ui.scroll_offset, 2);
    }

    #[test]
    fn grouping_and_view_metadata_are_stable() {
        assert_eq!(GroupingMode::None.label(), "none");
        assert_eq!(GroupingMode::None.next(), GroupingMode::Directory);
        assert_eq!(GroupingMode::Directory.next(), GroupingMode::Extension);
        assert_eq!(GroupingMode::Extension.next(), GroupingMode::None);

        let labels: Vec<&str> = ViewKind::ALL.iter().map(|v| v.label()).collect();
        assert!(labels.contains(&"Patra"));
        assert!(labels.contains(&"Sthana"));
        assert!(labels.contains(&"Ankita"));
        assert_eq!(ViewKind::Patra.english_hint(), "Files");
        assert!(ViewKind::Patra.is_enabled());
        assert!(ViewKind::Sthana.is_enabled());
        assert!(ViewKind::Smriti.is_enabled());
        assert!(!ViewKind::Itihasa.is_enabled());
    }

    #[test]
    fn switcher_states_filter_reset_and_wrap_selection() {
        let mut drishti = DrishtiSwitcherState::new();
        drishti.push_filter_char('d');
        assert!(drishti.matching_views().contains(&ViewKind::Sthana));
        drishti.reset();
        for c in "smi".chars() {
            drishti.push_filter_char(c);
        }
        assert_eq!(drishti.matching_views(), vec![ViewKind::Smriti]);
        drishti.select_previous();
        assert!(drishti.selected_view().is_some());
        drishti.pop_filter_char();
        assert_eq!(drishti.filter_query(), "sm");
        drishti.reset();
        assert_eq!(drishti.selected_index, 0);
        assert_eq!(drishti.filter_query(), "");

        let mut kriya = KriyaSuchiState::new();
        kriya.select_previous(3);
        assert_eq!(kriya.selected_index, 2);
        kriya.select_next(3);
        assert_eq!(kriya.selected_index, 0);
        kriya.push_filter_char('p');
        assert_eq!(kriya.filter_query(), "p");
        kriya.pop_filter_char();
        kriya.select_next(0);
        assert_eq!(kriya.selected_index, 0);
        kriya.reset();
        assert_eq!(kriya.filter_query(), "");
    }

    #[test]
    fn ksetra_input_cursor_completion_and_error_state_are_consistent() {
        let mut input = KsetraInputState::new();
        input.push_char('a');
        input.push_char('é');
        input.push_char('b');
        assert_eq!(input.input, "aéb");

        input.move_cursor_left();
        input.delete_char();
        assert_eq!(input.input, "aé");
        input.error = Some("old".to_string());
        input.pop_char();
        assert_eq!(input.input, "a");
        assert!(input.error.is_none());
        input.move_cursor_start();
        input.push_char('z');
        assert_eq!(input.input, "za");
        input.move_cursor_end();
        assert_eq!(input.cursor, input.input.len());

        input.set_completions(vec![
            "/tmp/a".to_string(),
            "/tmp/b".to_string(),
            "/tmp/c".to_string(),
        ]);
        input.select_previous_completion();
        assert_eq!(input.selected_completion, 2);
        input.select_next_completion();
        assert_eq!(input.selected_completion, 0);
        input.select_next_completion();
        input.apply_completion();
        assert_eq!(input.input, "/tmp/b");
        assert!(input.completions.is_empty());
    }

    #[test]
    fn preview_state_clear_toggle_and_search_lifecycle() {
        let mut preview = PreviewState::new();
        preview.path = Some("/tmp/file.rs".to_string());
        preview.title = "file.rs".to_string();
        preview.lines = vec![vec![StyledSegment {
            text: "needle".to_string(),
            style: TextStyle::default(),
        }]];
        preview.content_line_numbers = vec![Some(1)];
        preview.scroll = 2;
        preview.truncated = true;
        preview.is_loading = true;
        preview.toggle();
        assert!(!preview.is_visible);
        preview.toggle_line_numbers();
        assert!(preview.show_line_numbers);

        preview.search_query = "old".to_string();
        preview.start_search();
        assert_eq!(preview.search_input, "old");
        preview.insert_search_char('x');
        preview.cancel_search();
        assert_eq!(preview.search_input, "old");
        preview.search_input = "  new  ".to_string();
        preview.search_cursor = preview.search_input.len();
        preview.apply_search();
        assert_eq!(preview.search_query, "new");
        preview.clear_search();
        assert!(preview.search_query.is_empty());

        preview.clear();
        assert!(preview.path.is_none());
        assert!(preview.lines.is_empty());
        assert_eq!(preview.scroll, 0);
        assert!(!preview.is_loading);
        assert!(!preview.truncated);
    }
}
