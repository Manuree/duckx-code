use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::action::{
    CommandBarAction, CompletionAction, FindAction, Focus, PaneDirection, PaneSelectAction,
    PickerAction, PromptAction, ReplaceAction, SemanticAction, SettingsAction, SidebarAction,
};
use crate::buffer::{Buffer, Movement};
use crate::command::{
    CommandBar, CommandContext, CommandId, CommandSpec, NameSource, find_command, ghost_suffix,
    is_known_name, is_line_number, name_prefix, name_source, spec, suggestions, unavailable_reason,
};
use crate::explorer::Explorer;
use crate::jobs::{AfterSave, AppEvent, CloseBatch, Job, LoadKind};
use crate::layout::{self, Axis, EditorId, Layout, Surface, TabId};
use crate::picker::{self, FilePicker, IndexedFile};
use crate::services::clipboard::Clipboard;
use crate::services::encoding::{Decoded, FileStamp, OpenError, TextEncoding};
use crate::services::fs::Change;
use crate::services::git::DiffResult;
use crate::syntax::{self, SyntaxState};
use crate::theme::SyntaxRole;
use ropey::Rope;

mod agent;
mod convert;
mod lsp_nav;
mod lsp_servers;
pub use lsp_servers::{Dot, Found, ServerView};
mod lsp_sync;
mod modal;
mod mouse;
mod notice;
mod preview;

pub use convert::{ConvertTarget, LayoutMenuView, LayoutOs};
pub use notice::{NoticeKind, Placement, placement};
pub use preview::Preview;

pub use lsp_nav::{ActionView, ReferenceView};

pub use lsp_nav::{CompletionRow, CompletionView};
pub use lsp_sync::LspLabel;

/// Keeps the start of `text` and ends with `...` once it is wider than `max_cols`.
/// Line breaks are shown as spaces so the status line stays on one row.
fn replaced_message(matches: usize, files: usize) -> String {
    let match_word = if matches == 1 { "match" } else { "matches" };
    let file_word = if files == 1 { "file" } else { "files" };
    format!("Replaced {matches} {match_word} in {files} {file_word}")
}

/// What `copy-name`, `copy-path`, and `copy-relative-path` put on the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyKind {
    Name,
    Path,
    Relative,
}

/// Columns of a copied path shown in the status message.
const COPY_SHOWN: usize = 60;

/// Keeps the end of `text`, which is where a path's file name is.
fn truncate_start(text: &str, max_cols: usize) -> String {
    if text.width() <= max_cols {
        return text.to_string();
    }
    let budget = max_cols.saturating_sub(1);
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0;
    for grapheme in text.graphemes(true).rev() {
        if used + grapheme.width() > budget {
            break;
        }
        used += grapheme.width();
        kept.push(grapheme);
    }
    kept.reverse();
    format!("…{}", kept.concat())
}

fn truncate_end(text: &str, max_cols: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if flat.width() <= max_cols {
        return flat;
    }
    let budget = max_cols.saturating_sub(3);
    let mut out = String::new();
    for grapheme in flat.graphemes(true) {
        if out.width() + grapheme.width() > budget {
            break;
        }
        out.push_str(grapheme);
    }
    out.push_str("...");
    out
}

fn completed_input(spec: &CommandSpec) -> String {
    if spec.arg.is_some() {
        format!("{} ", spec.name)
    } else {
        spec.name.to_string()
    }
}

fn wrap_index(index: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (index as isize + delta).rem_euclid(len as isize) as usize
}

/// Lines kept visible above/below the cursor while scrolling.
pub const SCROLLOFF: usize = 3;

/// Longest gap between two `Esc` presses that still counts as a double `Esc`.
pub const DOUBLE_ESC_WINDOW: std::time::Duration = std::time::Duration::from_millis(400);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct View {
    pub scroll_y: usize,
    pub scroll_x: usize,
    pub width: usize,
    pub height: usize,
}

impl View {
    pub fn resize(&mut self, width: u16, height: u16) {
        self.width = width as usize;
        self.height = height as usize;
    }

    /// Adjusts scroll offsets so `(line, visual col)` stays on screen.
    pub fn scroll_to(&mut self, line: usize, col: usize) {
        if self.height > 0 {
            let off = SCROLLOFF.min(self.height.saturating_sub(1) / 2);
            if line < self.scroll_y + off {
                self.scroll_y = line.saturating_sub(off);
            } else if line + off >= self.scroll_y + self.height {
                self.scroll_y = line + off + 1 - self.height;
            }
        }
        if self.width > 0 {
            if col < self.scroll_x {
                self.scroll_x = col;
            } else if col >= self.scroll_x + self.width {
                self.scroll_x = col + 1 - self.width;
            }
        }
    }
}

/// Last bracket color pass, keyed by everything it read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BracketKey {
    epoch: u64,
    revision: u64,
    generation: u64,
    version: u64,
    tree: bool,
    start_line: usize,
    end_line: usize,
}

#[derive(Debug)]
struct BracketCache {
    key: BracketKey,
    colors: Vec<(usize, crate::brackets::BracketColor)>,
}

/// Cached visible syntax spans for one paint range.
#[derive(Debug, Clone)]
struct HighlightCache {
    generation: u64,
    version: u64,
    start_line: usize,
    end_line: usize,
    spans: Vec<(usize, usize, SyntaxRole)>,
}

/// One open document. Several tabs share a pane, and each keeps its own cursor.
#[derive(Debug)]
pub struct Tab {
    pub id: TabId,
    pub buffer: Buffer,
    pub path: Option<PathBuf>,
    pub view: View,
    /// Bytes differ from the last load or successful save.
    pub dirty: bool,
    saved_fingerprint: u64,
    /// Bumped when a load replaces the buffer, so an in-flight save of the old text is ignored.
    epoch: u64,
    load_generation: u64,
    load_baseline: u64,
    /// Bytes this tab will write on the next save.
    encoding: TextEncoding,
    /// Stamp from the last successful load or save. `None` until the file has been seen.
    disk: Option<FileStamp>,
    /// Disk stamp the user chose to keep editing over.
    kept: Option<FileStamp>,
    /// A failed decode. Saving is refused until a reload succeeds.
    readable: bool,
    loading: bool,
    saving: bool,
    stat_pending: bool,
    noted_missing: bool,
    /// Last `find` text in this tab. `find-next` and `replace` reuse it.
    find_query: Option<String>,
    /// Last replacement typed in REPLACE mode.
    replace_text: String,
    /// Highlight tree for `path`. `None` for plain text and files over the size cap.
    syntax: Option<SyntaxState>,
    /// Bumped when the buffer is replaced or the language changes, so an older parse is ignored.
    syntax_generation: u64,
    /// Last `highlights` result for the visible range. Cleared when the tree or range changes.
    highlight_cache: RefCell<Option<HighlightCache>>,
    /// Last `bracket_colors` result for the visible range.
    bracket_cache: RefCell<Option<BracketCache>>,
    /// Last `bracket_match` result, with the cursor it was for.
    match_cache: RefCell<Option<(BracketKey, usize, Option<crate::brackets::BracketMatch>)>>,
    /// Edits not yet sent to the language server.
    lsp_edits: Vec<crate::buffer::ByteEdit>,
    /// Last comparison with `HEAD`. Kept while a newer one is in flight so the gutter does not blink.
    diff: Option<CachedDiff>,
}

impl Tab {
    /// Syntax roles for `start_line..end_line`. Empty until a parse has landed.
    /// Tree-sitter spans are cached for the same generation/version/range; semantic tokens merge each call.
    pub fn highlights(
        &self,
        start_line: usize,
        end_line: usize,
        semantic: &[(usize, usize, SyntaxRole)],
    ) -> Vec<(usize, usize, SyntaxRole)> {
        let generation = self.syntax.as_ref().map(|s| s.generation()).unwrap_or(0);
        let version = self.syntax.as_ref().map(|s| s.version()).unwrap_or(0);
        let tree_spans = {
            let cache = self.highlight_cache.borrow();
            let reuse = cache.as_ref().is_some_and(|cache| {
                cache.generation == generation
                    && cache.version == version
                    && cache.start_line == start_line
                    && cache.end_line == end_line
            });
            if reuse {
                cache.as_ref().unwrap().spans.clone()
            } else {
                drop(cache);
                let spans = self
                    .syntax
                    .as_ref()
                    .map(|state| {
                        syntax::highlight_range(state, self.buffer.rope(), start_line, end_line)
                    })
                    .unwrap_or_default();
                *self.highlight_cache.borrow_mut() = Some(HighlightCache {
                    generation,
                    version,
                    start_line,
                    end_line,
                    spans: spans.clone(),
                });
                spans
            }
        };
        let mut spans = tree_spans;
        let rope = self.buffer.rope();
        for &(start, end, role) in semantic {
            let Ok(start) = rope.try_byte_to_char(start.min(rope.len_bytes())) else {
                continue;
            };
            let Ok(end) = rope.try_byte_to_char(end.min(rope.len_bytes())) else {
                continue;
            };
            if start < end {
                spans.push((start, end, role));
            }
        }
        spans.sort_by_key(|span| span.0);
        spans
    }

    /// Strings and comments on chars `start..end`, as a test for one char index.
    fn literal_test(&self, start: usize, end: usize) -> impl Fn(usize) -> bool + use<> {
        let ranges = self
            .syntax
            .as_ref()
            .map(|state| state.literal_ranges(self.buffer.rope(), start, end))
            .unwrap_or_default();
        move |at: usize| {
            let after = ranges.partition_point(|(from, _)| *from <= at);
            after > 0 && at < ranges[after - 1].1
        }
    }

    fn bracket_key(&self, start_line: usize, end_line: usize) -> BracketKey {
        BracketKey {
            epoch: self.epoch,
            revision: self.buffer.revision(),
            generation: self.syntax.as_ref().map(|s| s.generation()).unwrap_or(0),
            version: self.syntax.as_ref().map(|s| s.version()).unwrap_or(0),
            tree: self.syntax.as_ref().is_some_and(|s| s.has_tree()),
            start_line,
            end_line,
        }
    }

    /// The bracket at the cursor and its partner, when both are on lines
    /// `start_line..end_line`. A cursor bracket known to be unmatched is returned
    /// with [`Partner::Unmatched`](crate::brackets::Partner::Unmatched); a partner
    /// off screen or past the search limit gives `None` (Neovim's matchparen does the same).
    pub fn bracket_match(
        &self,
        start_line: usize,
        end_line: usize,
    ) -> Option<crate::brackets::BracketMatch> {
        let key = self.bracket_key(start_line, end_line);
        let head = self.buffer.selection().head;
        if let Some((cached, at, found)) = self.match_cache.borrow().as_ref()
            && *cached == key
            && *at == head
        {
            return *found;
        }
        let found = self.find_bracket_match(start_line, end_line);
        *self.match_cache.borrow_mut() = Some((key, head, found));
        found
    }

    fn find_bracket_match(
        &self,
        start_line: usize,
        end_line: usize,
    ) -> Option<crate::brackets::BracketMatch> {
        use crate::brackets::{MATCH_SCAN_CHARS, Partner, match_at_cursor};
        let rope = self.buffer.rope();
        let head = self.buffer.selection().head;
        let tree_pair = |at: usize| {
            self.syntax
                .as_ref()
                .and_then(|state| state.tree_pair(rope, at))
        };
        // Strings and comments near the cursor first; the whole search window only
        // when the scan gets that far.
        let near = self.literal_test(head.saturating_sub(4_096), head + 4_096);
        let far = std::cell::OnceCell::new();
        let literal = |at: usize| {
            if at.abs_diff(head) < 4_096 {
                near(at)
            } else {
                far.get_or_init(|| {
                    self.literal_test(
                        head.saturating_sub(MATCH_SCAN_CHARS + 1),
                        head + MATCH_SCAN_CHARS + 1,
                    )
                })(at)
            }
        };
        let found = match_at_cursor(rope, head, &tree_pair, &literal, MATCH_SCAN_CHARS)?;
        let visible = |at: usize| (start_line..end_line).contains(&rope.char_to_line(at));
        match found.partner {
            _ if !visible(found.at) => None,
            Partner::Found(mate) if visible(mate) => Some(found),
            Partner::Unmatched if !found.in_literal => Some(found),
            _ => None,
        }
    }

    /// Depth colors for the brackets on lines `start_line..end_line`, cached until
    /// the text, the tree, or the range changes.
    pub fn bracket_colors(
        &self,
        start_line: usize,
        end_line: usize,
    ) -> Vec<(usize, crate::brackets::BracketColor)> {
        let key = self.bracket_key(start_line, end_line);
        if let Some(cache) = self.bracket_cache.borrow().as_ref()
            && cache.key == key
        {
            return cache.colors.clone();
        }
        let rope = self.buffer.rope();
        let (scan_start, scan_end) = crate::brackets::color_scan_range(rope, start_line, end_line);
        let literal = self.literal_test(scan_start, scan_end);
        let colors = crate::brackets::colorize(rope, start_line, end_line, &literal);
        *self.bracket_cache.borrow_mut() = Some(BracketCache {
            key,
            colors: colors.clone(),
        });
        colors
    }

    /// The diff to draw, when one has landed for this path.
    pub fn file_diff(&self) -> Option<&crate::services::git::FileDiff> {
        let cached = self.diff.as_ref()?;
        if self.path.as_ref() != Some(&cached.path) {
            return None;
        }
        cached.result.as_diff()
    }
}

#[derive(Debug)]
struct CachedDiff {
    path: PathBuf,
    fingerprint: u64,
    result: DiffResult,
}

/// One editor pane. The layout addresses the pane; tabs live inside it.
#[derive(Debug)]
pub struct Editor {
    pub id: EditorId,
    tabs: Vec<Tab>,
    active: usize,
}

impl Editor {
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        let active = self.active;
        &mut self.tabs[active]
    }
}

fn fresh_tab(id: TabId, buffer: Buffer, path: Option<PathBuf>) -> Tab {
    let saved_fingerprint = buffer.fingerprint();
    Tab {
        id,
        buffer,
        path,
        view: View::default(),
        dirty: false,
        saved_fingerprint,
        epoch: 0,
        load_generation: 0,
        load_baseline: 0,
        encoding: TextEncoding::Utf8,
        disk: None,
        kept: None,
        readable: true,
        loading: false,
        saving: false,
        stat_pending: false,
        noted_missing: false,
        find_query: None,
        replace_text: String::new(),
        syntax: None,
        syntax_generation: 0,
        highlight_cache: RefCell::new(None),
        bracket_cache: RefCell::new(None),
        match_cache: RefCell::new(None),
        lsp_edits: Vec::new(),
        diff: None,
    }
}

fn fresh_editor(id: EditorId, tab: Tab) -> Editor {
    Editor {
        id,
        tabs: vec![tab],
        active: 0,
    }
}

/// One button on a confirmation dialog. The label is drawn as-is. `mnemonic` is
/// the underlined letter and the secondary shortcut; arrow keys do the choosing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogButton {
    pub label: &'static str,
    pub mnemonic: Option<char>,
    effect: ButtonEffect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonEffect {
    Affirm,
    Deny,
    Dismiss,
}

/// A confirmation dialog. Callers supply the title, message, and buttons.
/// The widget does not know whether it is asking about deleting a file or unsaved edits.
pub struct Prompt {
    pub title: String,
    pub message: String,
    pub buttons: Vec<DialogButton>,
    pub selected: usize,
    action: Pending,
}

fn reload_buttons() -> Vec<DialogButton> {
    vec![
        DialogButton {
            label: "Reload",
            mnemonic: Some('r'),
            effect: ButtonEffect::Affirm,
        },
        DialogButton {
            label: "Keep",
            mnemonic: Some('k'),
            effect: ButtonEffect::Deny,
        },
    ]
}

fn confirm_buttons() -> Vec<DialogButton> {
    vec![
        DialogButton {
            label: "Yes",
            mnemonic: Some('y'),
            effect: ButtonEffect::Affirm,
        },
        DialogButton {
            label: "No",
            mnemonic: Some('n'),
            effect: ButtonEffect::Deny,
        },
        DialogButton {
            label: "Cancel",
            mnemonic: None,
            effect: ButtonEffect::Dismiss,
        },
    ]
}

/// Where FIND is aimed. The explorer searches files; the editor searches the buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FindScope {
    Buffer,
    Files,
}

/// The query typed while the status badge reads `FIND`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindMode {
    pub query: String,
    scope: FindScope,
}

impl FindMode {
    fn searches_files(&self) -> bool {
        self.scope == FindScope::Files
    }
}

/// A file search whose matches are listed in the explorer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFind {
    query: String,
    generation: u64,
}

/// Where REPLACE writes. Files replaces the FILTER search across files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplaceScope {
    Buffer,
    Files,
}

/// The selected text and the replacement typed while the badge reads `REPLACE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceMode {
    /// Text captured from the selection, or from the last search.
    needle: String,
    /// Replacement typed in this mode. Empty deletes the match.
    replacement: String,
    /// Replacements made here that `Up` can still undo.
    undos: u32,
    scope: ReplaceScope,
}

impl ReplaceMode {
    fn searches_files(&self) -> bool {
        self.scope == ReplaceScope::Files
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchSeek {
    First,
    Next,
    Prev,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    Quit,
    Close,
    /// `close-all` or `close-view` still has more tabs to close.
    CloseBatch(CloseBatch),
    Open(PathBuf),
    /// Open another folder after every unsaved tab has been saved or skipped.
    Workspace(PathBuf),
    Delete(Vec<PathBuf>),
    /// Read the tab from disk again. `stamp` is the outside change the user can choose to keep.
    Reload {
        encoding: Option<TextEncoding>,
        stamp: Option<FileStamp>,
    },
}

/// A short notice floating above the status bar: a transient message (see
/// [`notice`]) or an assistant reply that landed while its panel was hidden.
pub struct Snackbar {
    pub text: String,
    /// Border and title color: error red, warning, success green, or info.
    pub kind: NoticeKind,
    /// Drawn in the top border, such as ` Done ` or ` Assistant · F6 `.
    pub title: &'static str,
    /// An assistant reply. Opening the panel clears it; other notices stay.
    pub assistant: bool,
    pub until: std::time::Instant,
}

pub struct App {
    /// Delete provider was pressed once for this named provider; the next `Enter` removes it.
    provider_delete_armed: Option<String>,
    editors: Vec<Editor>,
    active: EditorId,
    next_id: u64,
    next_tab: u64,
    layout: Layout,
    pub command_bar: Option<CommandBar>,
    /// Last command run while an editor was focused.
    pub recent_command: Option<CommandId>,
    /// Last command run while the explorer was focused.
    recent_explorer: Option<CommandId>,
    /// One-shot message, cleared by the next action. Transient ones are moved
    /// to the snackbar by [`App::flush_notice`]; state text stays on the status line.
    pub message: Option<String>,
    /// The message [`App::flush_notice`] last looked at, so it is shown once.
    notice_seen: Option<String>,
    /// The Show hidden files value the tree and file index were last asked for.
    hidden_applied: bool,
    /// A reply that arrived while the assistant panel was hidden. Drawn above
    /// the status bar until it expires or the panel opens.
    pub snackbar: Option<Snackbar>,
    pub clipboard: Clipboard,
    pub branch: Option<String>,
    pub explorer: Explorer,
    /// Workspace-relative file to select once the tree scan that `reveal` started finishes.
    reveal_file: Option<PathBuf>,
    /// Workspace-relative entry made by `new-file` or `new-folder`, selected once a
    /// tree scan lists it.
    reveal_created: Option<PathBuf>,
    /// Preferred explorer column width. Drawing clamps it to half the terminal.
    sidebar_width: u16,
    /// Rows the user chose for the assistant panel. `None` keeps the automatic height.
    agent_height: Option<u16>,
    /// File picker modal. `None` while it is closed.
    pub file_picker: Option<FilePicker>,
    /// Last workspace walk, reused so the next picker opens before the refresh finishes.
    pub(crate) file_index: Option<CachedFiles>,
    index_generation: u64,
    /// Workspace-relative paths, most recently opened first.
    recent_files: Vec<String>,
    /// Last terminal size, so `Ctrl` + arrow uses the same rectangles as the screen.
    /// Size of the area the UI is laid out in: the terminal less the edge margin.
    screen_width: u16,
    screen_height: u16,
    /// Size of the terminal, and the cells the edge margin leaves on each side.
    /// See `ui::edge_margins`.
    terminal_size: (u16, u16),
    screen_margins: crate::ui::EdgeMargins,
    /// Background work queued by actions; drained and run by the main loop.
    jobs: Vec<Job>,
    pub should_quit: bool,
    /// PANE mode (`Ctrl+W`). Keys go to `input::route_pane_select` while it is set.
    pub pane_select: Option<PaneSelect>,
    pub prompt: Option<Prompt>,
    /// Settings page. `None` while it is closed.
    pub settings: Option<crate::settings::Page>,
    /// About page. Closed when false.
    pub about: bool,
    /// Color theme, syntax theme, and the styles widgets read.
    pub appearance: crate::theme::Appearance,
    pub editor_prefs: crate::settings::EditorPrefs,
    pub file_prefs: crate::settings::FilePrefs,
    pub ai: crate::settings::AiPrefs,
    /// Models the server listed for the Settings → AI Model row: `(url, names)`.
    pub listed_models: Option<(String, Vec<String>)>,
    /// The `/models` URL Settings asked for and is still waiting on.
    settings_models_pending: Option<String>,
    /// Why the last model listing for the Settings Model row failed, with its URL.
    listed_models_error: Option<(String, String)>,
    /// Provider, server, and model of the turn in flight. A reply adds them to the recent lists.
    agent_target: Option<(crate::settings::AiProvider, String, String)>,
    /// Sends prompts and tool results to the assistant worker. `None` in tests.
    agent_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::agent::AgentCommand>>,
    pub agent: crate::agent::Panel,
    key_overrides: std::collections::BTreeMap<String, String>,
    keys: crate::keys::KeyMap,
    /// A `settings.json` write is already queued.
    settings_save_inflight: bool,
    /// The themes changed again while that write was queued.
    settings_save_pending: bool,
    /// A save that still needs a path before `Pending` can continue.
    resume: Option<Pending>,
    /// Incremental search. The badge reads `FIND` while this is set.
    pub find_mode: Option<FindMode>,
    /// File search started from the explorer. The tree lists its matches.
    file_find: Option<FileFind>,
    /// Last file-search text. Opening FIND in the explorer puts it back.
    file_find_query: String,
    file_find_generation: u64,
    /// Last replacement typed for a FILTER replace.
    file_replace_text: String,
    file_replace_generation: u64,
    /// Shown after the file list refreshes, instead of the match count.
    replace_notice: Option<String>,
    /// Matches already applied to open buffers, added to the disk job's total.
    replace_buffers: (usize, usize),
    /// After this file finishes loading, enter buffer FIND for the query.
    reveal_find: Option<(PathBuf, String)>,
    /// Replacement. The badge reads `REPLACE` while this is set.
    pub replace_mode: Option<ReplaceMode>,
    /// Tabs the user chose not to save during quit or a workspace switch.
    quit_skipped: Vec<TabId>,
    /// Focus returns to the sidebar when the unsaved-changes flow is cancelled.
    prompt_restore_sidebar: bool,
    /// Messages for the language server worker; drained by the main loop.
    lsp_requests: Vec<crate::lsp::LspRequest>,
    /// Hover, definition, and completion requests. Appended after document sync.
    lsp_nav_requests: Vec<crate::lsp::LspRequest>,
    nav: lsp_nav::Nav,
    /// What the worker was last told about each file tab.
    lsp_docs: HashMap<TabId, lsp_sync::SyncedDoc>,
    pub diagnostics: crate::lsp::diagnostics::Diagnostics,
    /// Semantic tokens, byte ranges, painted over the tree-sitter colors.
    pub(crate) semantic: crate::lsp::semantic::SemanticTokens,
    /// Latest state per server group, with the program name that reported it.
    lsp_servers: HashMap<String, (String, crate::lsp::ServerStatus)>,
    /// The worker has not yet been told the language-server settings.
    lsp_prefs_dirty: bool,
    /// Which server each file goes to, built from the language-server settings.
    lsp_registry: crate::lsp::registry::Registry,
    /// Where each server command was found on `PATH`; `None` when it was not.
    /// A command missing from the map is still being looked for.
    lsp_found: HashMap<String, Option<PathBuf>>,
    /// Commands a background search is running for.
    lsp_finding: std::collections::HashSet<String>,
    /// Custom server whose fields are shown in Settings → Language servers.
    lsp_editing: Option<String>,
    /// `Delete` was pressed once on this custom server; the next `Delete` removes it.
    server_delete_armed: Option<String>,
    /// `diff` is showing gutter marks for every open file.
    show_diff: bool,
    /// `focus` fills the screen with the active buffer and hides the other chrome.
    focus_mode: bool,
    diff_generation: u64,
    /// The job already running for a tab: generation and the fingerprint it was given.
    diff_inflight: HashMap<TabId, (u64, u64)>,
    /// Announce the result of the toggle for this tab and fingerprint.
    diff_announce: Option<(TabId, u64)>,
    /// Folders remembered in `session.json`, newest first.
    sessions: Vec<crate::session::Session>,
    /// Language-server events from the previous folder are ignored until `ResetDone`.
    lsp_resetting: bool,
    /// Tree scan that has been queued or is running. `dirty` asks for one more pass.
    tree_scan: Option<TreeScan>,
    /// Read-only Markdown windows opened by `preview`.
    previews: Vec<Preview>,
    /// The last click and the drag in progress, for double-clicks and drag selection.
    mouse: mouse::MouseState,
    /// When the last `Esc` that had nothing to close was pressed. A second one within
    /// [`DOUBLE_ESC_WINDOW`] opens the Command Bar (Settings → Editor).
    idle_esc: Option<std::time::Instant>,
    /// Modal editing state (Settings → Editor → Modeless off). Unused while Modeless is on.
    pub(crate) modal_state: crate::modal::ModalState,
    /// Whether [`modal_state`](Self::modal_state) was set up for Modeless off; see `sync_modal`.
    modal_applied: bool,
    /// Rendered preview lines, reused until the source text, width, or theme changes.
    preview_cache: RefCell<Vec<preview::RenderedPreview>>,
    /// How many times a preview was laid out from scratch (cache misses).
    preview_renders: std::cell::Cell<usize>,
    /// The side picker opened by bare `preview`.
    preview_picker: Option<preview::PreviewPicker>,
    /// The side the picker highlights first: the last side used.
    preview_side: crate::action::Side,
    /// The `convert-keyboard` dropdown, open when the OS cannot pick the layout.
    layout_menu: Option<convert::LayoutMenu>,
    /// Installed OS layouts and the layout switch (`convert-keyboard`).
    layout_os: convert::LayoutOs,
}

struct TreeScan {
    root: PathBuf,
    dirty: bool,
}

pub(crate) struct CachedFiles {
    pub(crate) root: PathBuf,
    pub(crate) files: Arc<Vec<IndexedFile>>,
    pub(crate) truncated: bool,
}

impl App {
    /// Starts with an in-memory clipboard; the binary swaps in `Clipboard::system()`.
    pub fn new(buffer: Buffer, path: Option<PathBuf>) -> Self {
        let id = EditorId(0);
        let path = path.map(|path| locate(Path::new("."), path.clone()).unwrap_or(path));
        let mut app = Self {
            editors: vec![fresh_editor(id, fresh_tab(TabId(0), buffer, path))],
            active: id,
            next_id: 1,
            next_tab: 1,
            layout: Layout::Leaf(id),
            command_bar: None,
            recent_command: None,
            recent_explorer: None,
            message: None,
            snackbar: None,
            notice_seen: None,
            hidden_applied: false,
            clipboard: Clipboard::in_memory(),
            branch: None,
            explorer: Explorer::new(PathBuf::from(".")),
            reveal_file: None,
            reveal_created: None,
            sidebar_width: layout::SIDEBAR_WIDTH,
            agent_height: None,
            file_picker: None,
            file_index: None,
            index_generation: 0,
            recent_files: Vec::new(),
            screen_width: 120,
            screen_height: 40,
            terminal_size: (120, 40),
            screen_margins: crate::ui::EdgeMargins::default(),
            jobs: Vec::new(),
            should_quit: false,
            pane_select: None,
            prompt: None,
            settings: None,
            about: false,
            appearance: crate::theme::Appearance::builtin(),
            editor_prefs: crate::settings::EditorPrefs::default(),
            file_prefs: crate::settings::FilePrefs::default(),
            ai: crate::settings::AiPrefs::default(),
            listed_models: None,
            settings_models_pending: None,
            listed_models_error: None,
            agent_target: None,
            agent_tx: None,
            provider_delete_armed: None,
            agent: crate::agent::Panel::default(),
            key_overrides: std::collections::BTreeMap::new(),
            keys: crate::keys::KeyMap::defaults(),
            settings_save_inflight: false,
            settings_save_pending: false,
            resume: None,
            quit_skipped: Vec::new(),
            prompt_restore_sidebar: false,
            find_mode: None,
            file_find: None,
            file_find_query: String::new(),
            file_find_generation: 0,
            file_replace_text: String::new(),
            file_replace_generation: 0,
            replace_notice: None,
            replace_buffers: (0, 0),
            reveal_find: None,
            replace_mode: None,
            lsp_requests: Vec::new(),
            lsp_nav_requests: Vec::new(),
            nav: lsp_nav::Nav::default(),
            lsp_docs: HashMap::new(),
            diagnostics: Default::default(),
            semantic: Default::default(),
            lsp_servers: HashMap::new(),
            lsp_prefs_dirty: false,
            lsp_registry: crate::lsp::registry::Registry::new(&crate::settings::LspPrefs::default()),
            lsp_found: HashMap::new(),
            lsp_finding: std::collections::HashSet::new(),
            lsp_editing: None,
            server_delete_armed: None,
            show_diff: false,
            focus_mode: false,
            diff_generation: 1,
            diff_inflight: HashMap::new(),
            diff_announce: None,
            sessions: Vec::new(),
            lsp_resetting: false,
            tree_scan: None,
            previews: Vec::new(),
            mouse: mouse::MouseState::default(),
            idle_esc: None,
            modal_state: crate::modal::ModalState::default(),
            modal_applied: false,
            preview_cache: RefCell::new(Vec::new()),
            preview_renders: std::cell::Cell::new(0),
            preview_picker: None,
            layout_menu: None,
            layout_os: convert::LayoutOs::default(),
            preview_side: crate::action::Side::Right,
        };
        app.configure_syntax(TabId(0));
        app
    }

    pub fn show_diff(&self) -> bool {
        self.show_diff
    }

    /// The screen is only the active buffer. The title, status bar, sidebar, and
    /// other windows stay hidden until `focus` is run again.
    pub fn focus_mode(&self) -> bool {
        self.focus_mode
    }

    /// The status line is the command, find, or replace input.
    pub fn composer_open(&self) -> bool {
        self.command_bar.is_some() || self.find_mode.is_some() || self.replace_mode.is_some()
    }

    pub fn is_dirty(&self) -> bool {
        self.active_editor().tab().dirty
    }

    pub fn buffer(&self) -> &Buffer {
        &self.active_editor().tab().buffer
    }

    /// Encoding the focused file will be saved as.
    pub fn encoding_label(&self) -> &'static str {
        self.active_editor().tab().encoding.label()
    }

    /// Records the encoding and disk stamp of a file that was read before the loop started.
    pub fn note_opened(&mut self, encoding: TextEncoding, stamp: FileStamp) {
        if let Some(tab) = self.find_tab_mut(self.active_tab_id()) {
            tab.encoding = encoding;
            tab.disk = Some(stamp);
            tab.readable = true;
            tab.noted_missing = false;
        }
    }

    /// The focused tab has a path whose bytes could not be decoded.
    pub fn mark_unreadable(&mut self, message: String) {
        if let Some(tab) = self.find_tab_mut(self.active_tab_id()) {
            tab.readable = false;
            tab.disk = None;
        }
        self.message = Some(message);
    }

    /// Queues a stamp check for every open file that is not already being read, saved, or checked.
    /// Returns how many checks were queued so the UI loop can skip a redraw when nothing changed.
    pub fn watch_files(&mut self) -> usize {
        if self.prompt.is_some() {
            return 0;
        }
        let mut jobs = Vec::new();
        for editor in &mut self.editors {
            for tab in &mut editor.tabs {
                let Some(path) = tab.path.clone() else {
                    continue;
                };
                let Some(stamp) = tab.disk else {
                    continue;
                };
                if tab.loading || tab.saving || tab.stat_pending || !tab.readable {
                    continue;
                }
                tab.stat_pending = true;
                jobs.push(Job::StatFile {
                    tab_id: tab.id,
                    path,
                    stamp,
                });
            }
        }
        let n = jobs.len();
        self.jobs.extend(jobs);
        n
    }

    pub fn buffer_mut(&mut self) -> &mut Buffer {
        &mut self.active_editor_mut().tab_mut().buffer
    }

    pub fn path(&self) -> Option<&std::path::Path> {
        self.active_editor().tab().path.as_deref()
    }

    pub fn view(&self) -> &View {
        &self.active_editor().tab().view
    }

    pub fn view_mut(&mut self) -> &mut View {
        &mut self.active_editor_mut().tab_mut().view
    }

    fn active_tab_id(&self) -> TabId {
        self.active_editor().tab().id
    }

    pub(crate) fn sidebar_width(&self) -> u16 {
        self.sidebar_width
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn active_id(&self) -> EditorId {
        self.active
    }

    pub fn editor(&self, id: EditorId) -> &Editor {
        self.editors
            .iter()
            .find(|editor| editor.id == id)
            .expect("editor id is in the layout")
    }

    /// Sizes every visible pane and scrolls it so its own cursor stays in view.
    pub fn resize_panes(&mut self, panes: &[(EditorId, u16, u16)]) {
        for &(id, width, height) in panes {
            let Some(editor) = self.editors.iter_mut().find(|editor| editor.id == id) else {
                continue;
            };
            let tab = editor.tab_mut();
            tab.view.resize(width, height);
            let (line, col) = tab.buffer.cursor_line_col();
            tab.view.scroll_to(line, col);
            self.size_preview(id, width, height);
        }
    }

    fn active_editor(&self) -> &Editor {
        self.editor(self.active)
    }

    fn active_editor_mut(&mut self) -> &mut Editor {
        let active = self.active;
        self.editors
            .iter_mut()
            .find(|editor| editor.id == active)
            .expect("active editor exists")
    }

    /// The terminal's size. The UI is laid out in `content_area`, which is smaller
    /// by the edge margin on every side when that setting is on.
    pub fn set_screen_size(&mut self, width: u16, height: u16) {
        self.terminal_size = (width, height);
        self.sync_screen();
    }

    /// Work out the edge margin and the layout area from the terminal size and
    /// the setting. Runs on every resize and every mouse event, so a toggle
    /// never leaves clicks mapped to the old layout.
    fn sync_screen(&mut self) {
        let (width, height) = self.terminal_size;
        let margins = crate::ui::edge_margins(&self.editor_prefs, width, height);
        let area = crate::ui::content_area(margins, width, height);
        self.screen_margins = margins;
        self.screen_width = area.width;
        self.screen_height = area.height;
    }

    /// Where the UI is laid out, from (0, 0): the terminal less the edge margins.
    /// The screen draws it `screen_margins.left` and `.top` cells in.
    pub fn content_area(&self) -> ratatui::layout::Rect {
        ratatui::layout::Rect::new(0, 0, self.screen_width, self.screen_height)
    }

    pub fn styles(&self) -> &crate::theme::UiStyles {
        &self.appearance.styles
    }

    /// Reads `settings.json` and user theme files from `dir`. Built-ins stay in place
    /// when the directory is empty.
    pub fn load_appearance(&mut self, dir: &Path) {
        let (appearance, file, warning) = crate::theme::Appearance::load(dir);
        self.appearance = appearance;
        self.editor_prefs = file.editor;
        self.file_prefs = file.files;
        self.ai = file.ai;
        self.key_overrides = file.keybindings;
        self.keys = crate::keys::KeyMap::resolve(&self.key_overrides);
        self.apply_editor_prefs();
        self.lsp_prefs_dirty = true;
        self.sync_show_hidden();
        if let Some(warning) = warning {
            self.message = Some(warning);
        }
    }

    /// Reads `session.json` into memory. The command bar lists these folders without touching disk.
    pub fn load_sessions(&mut self, path: &Path) {
        self.sessions = crate::session::read_all(path);
    }

    /// The remembered session for `root`, if this process has loaded one.
    pub fn saved_session(&self, root: &Path) -> Option<crate::session::Session> {
        self.sessions
            .iter()
            .find(|session| crate::session::same_directory(&session.root, root))
            .cloned()
    }

    /// Folder, saved files, cursors, splits, and the sidebar. Untitled text is left out.
    pub fn session_snapshot(&self) -> Option<crate::session::Session> {
        let root = std::path::absolute(&self.explorer.root).ok()?;
        if !root.is_dir() {
            return None;
        }
        Some(crate::session::Session {
            version: crate::session::VERSION,
            root: root.clone(),
            sidebar: crate::session::Sidebar {
                open: self.explorer.open,
                width: self.sidebar_width,
                expanded: self
                    .explorer
                    .expanded_paths()
                    .iter()
                    .map(|path| crate::session::display_rel(path))
                    .collect(),
            },
            sidebar_focused: self.explorer.open && self.explorer.focused,
            layout: self.snapshot_layout(&self.layout, &root),
        })
    }

    fn snapshot_layout(&self, layout: &Layout, root: &Path) -> crate::session::SessionLayout {
        match layout {
            Layout::Leaf(id) => {
                let editor = self.editor(*id);
                let mut tabs = Vec::new();
                let mut active = 0;
                for (index, tab) in editor.tabs().iter().enumerate() {
                    let Some(path) = tab.path.as_deref() else {
                        continue;
                    };
                    let Some(rel) = relative_to(root, path) else {
                        continue;
                    };
                    let text = crate::session::display_rel(&rel);
                    if text.is_empty() {
                        continue;
                    }
                    if index == editor.active_index() {
                        active = tabs.len();
                    }
                    let (line, col) = tab.buffer.cursor_line_char();
                    tabs.push(crate::session::SessionTab {
                        path: text,
                        line,
                        col,
                    });
                }
                crate::session::SessionLayout::Leaf {
                    selected: *id == self.active,
                    active,
                    tabs,
                }
            }
            Layout::Split { first, second, .. } if matches!(**first, Layout::Leaf(id) if self.is_preview(id)) => {
                self.snapshot_layout(second, root)
            }
            Layout::Split { first, second, .. } if matches!(**second, Layout::Leaf(id) if self.is_preview(id)) => {
                self.snapshot_layout(first, root)
            }
            Layout::Split {
                axis,
                first,
                second,
            } => crate::session::SessionLayout::Split {
                axis: *axis,
                first: Box::new(self.snapshot_layout(first, root)),
                second: Box::new(self.snapshot_layout(second, root)),
            },
        }
    }

    /// Replaces the editors with `session`. Files that are gone are skipped.
    /// Each remaining file is queued to load off the UI thread.
    pub fn restore_session(&mut self, session: crate::session::Session) {
        self.jobs.clear();
        self.install_session(session);
    }

    /// Replaces the editors with `session`. Files that are gone are skipped.
    /// Each remaining file is queued to load off the UI thread.
    /// Jobs already queued, such as the session write, stay in place.
    /// `false` when the session is the wrong version or its folder is gone.
    fn install_session(&mut self, session: crate::session::Session) -> bool {
        if session.version != crate::session::VERSION || !session.root.is_dir() {
            return false;
        }
        let mut explorer = Explorer::new(session.root.clone());
        explorer.open = session.sidebar.open;
        explorer.focused = session.sidebar_focused && session.sidebar.open;
        explorer.set_expanded(
            session
                .sidebar
                .expanded
                .iter()
                .filter_map(|path| crate::session::rel_path(path)),
        );
        self.explorer = explorer;
        if session.sidebar.width >= layout::SIDEBAR_MIN_WIDTH {
            self.sidebar_width = session.sidebar.width;
        }
        self.editors.clear();
        let mut loads = Vec::new();
        let (layout, selected) = self.materialize_session(&session.layout, &mut loads);
        self.layout = layout;
        self.active = selected.unwrap_or_else(|| first_leaf(&self.layout));
        for (id, tab_id, path, line, col) in loads {
            self.start_load(
                id,
                tab_id,
                path,
                LoadKind::Open {
                    encoding: None,
                    place: Some((line, col)),
                    focus: false,
                },
                true,
            );
        }
        if self.explorer.open {
            self.queue_tree_scan(true);
        }
        true
    }

    fn materialize_session(
        &mut self,
        node: &crate::session::SessionLayout,
        loads: &mut Vec<(EditorId, TabId, PathBuf, usize, usize)>,
    ) -> (Layout, Option<EditorId>) {
        match node {
            crate::session::SessionLayout::Leaf {
                selected,
                active,
                tabs,
            } => {
                let id = EditorId(self.next_id);
                self.next_id += 1;
                let mut built = Vec::new();
                let mut active_index = 0;
                let mut saw_active = false;
                for (index, tab) in tabs.iter().enumerate() {
                    let Some(path) = crate::session::join_rel(&self.explorer.root, &tab.path)
                    else {
                        continue;
                    };
                    if !path.is_file() {
                        continue;
                    }
                    if index == *active {
                        active_index = built.len();
                        saw_active = true;
                    }
                    let fresh = self.alloc_tab(self.style_buffer(Buffer::new()), None);
                    loads.push((id, fresh.id, path, tab.line, tab.col));
                    built.push(fresh);
                }
                if built.is_empty() {
                    built.push(self.alloc_tab(self.style_buffer(Buffer::new()), None));
                    active_index = 0;
                } else if !saw_active {
                    active_index = 0;
                }
                self.editors.push(Editor {
                    id,
                    tabs: built,
                    active: active_index,
                });
                (Layout::Leaf(id), selected.then_some(id))
            }
            crate::session::SessionLayout::Split {
                axis,
                first,
                second,
            } => {
                let (first, focus_first) = self.materialize_session(first, loads);
                let (second, focus_second) = self.materialize_session(second, loads);
                (
                    Layout::Split {
                        axis: *axis,
                        first: Box::new(first),
                        second: Box::new(second),
                    },
                    focus_first.or(focus_second),
                )
            }
        }
    }

    pub fn keys(&self) -> &crate::keys::KeyMap {
        &self.keys
    }

    pub fn capturing(&self) -> bool {
        self.settings.as_ref().is_some_and(|page| page.capture)
    }

    /// A settings row is accepting typed text.
    pub fn drafting(&self) -> bool {
        self.settings
            .as_ref()
            .is_some_and(|page| page.text.is_some())
    }

    pub fn attach_agent(
        &mut self,
        tx: tokio::sync::mpsc::UnboundedSender<crate::agent::AgentCommand>,
    ) {
        self.agent_tx = Some(tx);
        // What earlier sessions learned about models without tools or think.
        crate::agent::provider_seed_detected(&self.ai.detected);
    }

    /// Rows the assistant panel takes. Zero unless the prompt itself is focused.
    /// Grows with the prompt (up to 8 wrapped lines) so multi-line input stays visible.
    pub fn agent_rows(&self) -> u16 {
        if self.focus() != Focus::Agent {
            return 0;
        }
        let height = self.screen_height;
        if height < 10 {
            return 0;
        }
        let limit = height.saturating_sub(6).max(4);
        if let Some(chosen) = self.agent_height {
            return chosen.clamp(4, limit);
        }
        let base = 8.min(height / 3).max(4);
        let width = self.screen_width.saturating_sub(2).saturating_sub(3).max(1) as usize;
        let prompt_lines = crate::agent::wrap_rows(&self.agent.prompt, width)
            .len()
            .clamp(1, 8) as u16;
        // Keep the previous minimum panel size; grow when the prompt needs more rows.
        let grown = 3u16.saturating_add(prompt_lines);
        // Slash / @ hints need rows above the prompt (command-bar style).
        let hint_rows = match &self.agent.popup {
            Some(crate::agent::AgentPopup::Slash { filter, .. }) => {
                crate::agent::filter_commands(filter).len().clamp(1, 8) as u16
            }
            Some(crate::agent::AgentPopup::Mention { paths, .. }) => paths.len().clamp(1, 8) as u16,
            None => 0,
        };
        let with_hints = grown.max(base).saturating_add(hint_rows);
        with_hints
            .min(height.saturating_sub(6))
            .max(4)
            .max(if hint_rows > 0 {
                // Border (2) + prompt (1) + at least one hint row.
                3u16.saturating_add(hint_rows).max(4)
            } else {
                4
            })
    }

    pub fn focus(&self) -> Focus {
        if self.prompt.is_some() {
            Focus::Prompt
        } else if self.preview_picker.is_some() {
            Focus::PreviewSide
        } else if self.layout_menu.is_some() {
            Focus::LayoutMenu
        } else if self.command_bar.is_some() {
            Focus::CommandBar
        } else if self.about {
            Focus::About
        } else if self.settings.is_some() {
            Focus::Settings
        } else if self.file_picker.is_some() {
            Focus::FilePicker
        } else if self.replace_mode.is_some() {
            Focus::Replace
        } else if self.find_mode.is_some() {
            Focus::Find
        } else if self.completion_view().is_some() {
            Focus::CompletionPopup
        } else if self.reference_view().is_some() || self.action_view().is_some() {
            Focus::ActionMenu
        } else if self.agent.open && self.agent.focused {
            Focus::Agent
        } else if self.explorer.open && self.explorer.focused {
            Focus::Sidebar
        } else {
            Focus::Editor
        }
    }

    pub fn recent_for(&self, context: CommandContext) -> Option<CommandId> {
        match context {
            CommandContext::Editor => self.recent_command,
            CommandContext::Explorer => self.recent_explorer,
        }
    }

    pub fn take_jobs(&mut self) -> Vec<Job> {
        std::mem::take(&mut self.jobs)
    }

    /// Results from background jobs. Stale results for a different root are dropped.
    pub fn handle_event(&mut self, event: AppEvent) {
        self.handle_event_inner(event);
        self.prune_previews();
    }

    fn handle_event_inner(&mut self, event: AppEvent) {
        match event {
            AppEvent::TreeScanned { root, entries } if self.same_root(&root) => {
                self.explorer.set_entries(entries);
                self.finish_reveal_file();
                self.finish_reveal_created();
                if self.file_find.is_some() {
                    self.refresh_file_find();
                }
                if self.file_picker.is_some() {
                    self.queue_index();
                }
                if self.take_tree_follow_up(&root) {
                    self.queue_tree_scan(true);
                }
            }
            AppEvent::ProgramsFound(found) => self.programs_found(found),
            AppEvent::GitStatus { root, statuses } if self.same_root(&root) => {
                self.explorer.git = statuses;
            }
            AppEvent::FileSaved {
                editor_id,
                tab_id,
                path,
                fingerprint,
                epoch,
                after,
                result,
            } => self.finish_save(editor_id, tab_id, path, fingerprint, epoch, after, result),
            AppEvent::FileLoaded {
                editor_id,
                tab_id,
                path,
                generation,
                kind,
                result,
            } => self.finish_load(editor_id, tab_id, path, generation, kind, result),
            AppEvent::FileStatted {
                tab_id,
                path,
                stamp,
                result,
            } => self.finish_stat(tab_id, path, stamp, result),
            AppEvent::FilesChanged { root, outcome } if self.same_root(&root) => {
                self.finish_files(outcome);
            }
            AppEvent::FilesFound {
                root,
                generation,
                hits,
            } if self.same_root(&root) => self.finish_file_find(generation, hits),
            AppEvent::FilesReplaced {
                root,
                generation,
                matches,
                files,
                errors,
            } if self.same_root(&root) => {
                self.finish_file_replace(generation, matches, files, errors)
            }
            AppEvent::FilesPatched { files, errors } => {
                let mut message = if files == 1 {
                    "Updated 1 file".to_string()
                } else {
                    format!("Updated {files} files")
                };
                if let Some(err) = errors.first() {
                    message = format!("{message}. {err}");
                }
                self.message = Some(message);
            }
            AppEvent::TextWritten { result, .. } => {
                self.settings_save_inflight = false;
                if let Err(message) = result {
                    self.message = Some(message);
                }
                if self.settings_save_pending {
                    self.queue_settings_save();
                }
            }
            AppEvent::FilesIndexed {
                root,
                generation,
                files,
                truncated,
            } if self.same_root(&root) && generation == self.index_generation => {
                self.file_index = Some(CachedFiles {
                    root,
                    files: Arc::new(files),
                    truncated,
                });
                if let Some(picker) = &mut self.file_picker {
                    picker.truncated = truncated;
                    picker.refreshing = !picker.rows.is_empty();
                    picker.scanning = picker.rows.is_empty();
                }
                if self.file_picker.is_some() {
                    let preserve = self
                        .file_picker
                        .as_ref()
                        .is_some_and(|picker| !picker.rows.is_empty());
                    self.queue_filter(!preserve);
                }
                // @file popup may have opened before the index finished.
                if matches!(
                    self.agent.popup,
                    Some(crate::agent::AgentPopup::Mention { .. })
                ) {
                    self.refresh_agent_popup();
                }
            }
            AppEvent::PickerFiltered {
                generation,
                indices,
                total,
            } if self
                .file_picker
                .as_ref()
                .is_some_and(|picker| picker.pending_generation == generation) =>
            {
                self.apply_picker_rows(indices, total);
            }
            AppEvent::Parsed {
                tab_id,
                generation,
                version,
                parsed,
            } => self.finish_parse(tab_id, generation, version, parsed),
            AppEvent::GitDiff {
                tab_id,
                path,
                generation,
                fingerprint,
                result,
            } => self.finish_diff(tab_id, path, generation, fingerprint, result),
            AppEvent::AgentDisk {
                turn,
                call_id,
                result,
                open,
                read,
            } => {
                if turn == self.agent.turn && self.agent.busy {
                    if let Some((path, fingerprint)) = read {
                        self.agent
                            .reads
                            .insert(path, crate::agent::ReadMark::Disk(fingerprint));
                    }
                    if let Some(path) = open {
                        self.agent_opened_new_file(&path);
                        if self.agent_may_move_view() {
                            self.open_path(path);
                        } else {
                            self.open_in_background(path);
                        }
                    }
                }
                self.reply_tool(turn, call_id, result);
            }
            AppEvent::SessionSaved {
                result: Err(message),
            } => {
                self.message = Some(message);
            }
            AppEvent::GitBranch { root, name } if self.same_root(&root) => {
                self.branch = name;
            }
            AppEvent::ModelsListed { url, result } => {
                if self.settings_models_pending.as_deref() == Some(url.as_str()) {
                    self.settings_models_pending = None;
                    match &result {
                        Ok(names) => {
                            self.listed_models = Some((url.clone(), names.clone()));
                            self.listed_models_error = None;
                        }
                        Err(err) => {
                            self.listed_models_error = Some((url.clone(), err.clone()));
                        }
                    }
                }
                self.models_listed(&url, result);
            }
            _ => {}
        }
    }

    /// Drops the current tree, then attaches a highlighter for the tab's path.
    /// Used when the buffer text is replaced wholesale.
    fn reset_syntax(&mut self, tab_id: TabId) {
        if let Some(tab) = self.find_tab_mut(tab_id) {
            tab.syntax = None;
        }
        self.configure_syntax(tab_id);
    }

    /// Attaches a highlighter when `path` names a supported language, and queues a parse.
    fn configure_syntax(&mut self, tab_id: TabId) {
        let Some(tab) = self.find_tab(tab_id) else {
            return;
        };
        let language = tab
            .path
            .as_deref()
            .and_then(syntax::Language::detect)
            .filter(|_| tab.buffer.rope().len_bytes() <= syntax::MAX_HIGHLIGHT_BYTES);
        let Some(language) = language else {
            if let Some(tab) = self.find_tab_mut(tab_id) {
                tab.syntax = None;
            }
            return;
        };
        let version = self
            .find_tab(tab_id)
            .map(|tab| tab.buffer.revision())
            .unwrap_or(0);
        let same = self
            .find_tab(tab_id)
            .and_then(|tab| tab.syntax.as_ref())
            .is_some_and(|state| state.language() == language);
        if !same {
            let tab = self.find_tab_mut(tab_id).expect("tab exists");
            tab.syntax_generation = tab.syntax_generation.wrapping_add(1);
            let generation = tab.syntax_generation;
            tab.syntax = Some(SyntaxState::fresh(language, generation, version));
        }
        self.queue_parse(tab_id);
    }

    fn sync_tab_syntax(&mut self, tab_id: TabId) {
        let Some(tab) = self.find_tab_mut(tab_id) else {
            return;
        };
        let (version, edits) = tab.buffer.take_edits();
        if edits.is_empty() {
            return;
        }
        tab.lsp_edits.extend_from_slice(&edits);
        if tab.buffer.rope().len_bytes() > syntax::MAX_HIGHLIGHT_BYTES {
            tab.syntax = None;
            return;
        }
        let Some(state) = tab.syntax.as_mut() else {
            return;
        };
        state.apply_edits(&edits);
        state.set_version(version);
        state.set_dirty(true);
        self.queue_parse(tab_id);
    }

    fn queue_parse(&mut self, tab_id: TabId) {
        let Some(request) = self.parse_request(tab_id) else {
            return;
        };
        if let Some(state) = self
            .find_tab_mut(tab_id)
            .and_then(|tab| tab.syntax.as_mut())
        {
            state.set_in_flight(true);
            state.set_dirty(false);
        }
        self.jobs.push(Job::Parse { tab_id, request });
    }

    fn parse_request(&self, tab_id: TabId) -> Option<syntax::ParseInput> {
        let tab = self.find_tab(tab_id)?;
        let state = tab.syntax.as_ref()?;
        if state.in_flight() || !state.dirty() {
            return None;
        }
        if tab.buffer.rope().len_bytes() > syntax::MAX_HIGHLIGHT_BYTES {
            return None;
        }
        // Rope::clone is O(1) (shared chunks); no to_string on the UI thread.
        Some(syntax::ParseInput {
            language: state.language(),
            generation: state.generation(),
            version: state.version(),
            rope: tab.buffer.rope().clone(),
            old: state.snapshot(),
        })
    }

    fn finish_parse(
        &mut self,
        tab_id: TabId,
        generation: u64,
        version: u64,
        parsed: Option<syntax::Parsed>,
    ) {
        let current = self
            .find_tab(tab_id)
            .and_then(|tab| tab.syntax.as_ref())
            .is_some_and(|state| state.generation() == generation);
        if !current {
            return;
        }
        let state = self
            .find_tab_mut(tab_id)
            .and_then(|tab| tab.syntax.as_mut())
            .expect("syntax generation matched");
        state.set_in_flight(false);
        if state.version() != version {
            state.set_dirty(true);
        } else if let Some(parsed) = parsed {
            state.install(parsed);
        }
        self.queue_parse(tab_id);
    }

    /// Settings → AI → Detected limits: the current model is asked for tools and
    /// think again on the next turn.
    fn forget_detected(&mut self) {
        let keys = self.ai.detected_keys();
        if keys.is_empty() {
            self.message = Some(if self.ai.model_key().is_none() {
                "Set a model first".to_string()
            } else {
                "Nothing detected for this model".to_string()
            });
            return;
        }
        crate::agent::forget_detected(&keys);
        self.ai.reset(crate::settings::SettingId::AiDetected);
        self.message = Some(format!(
            "Forgot what {} could not do; it is asked again next turn",
            self.ai.model.trim()
        ));
        self.queue_settings_save();
    }

    /// Delete provider: the first `Enter` asks, the second removes it.
    fn delete_named_provider(&mut self, armed: Option<String>) {
        let Some(index) = self.ai.active_named() else {
            self.message = Some("Only for a named provider. Add one first".to_string());
            return;
        };
        let name = self.ai.named[index].name.clone();
        if armed.as_deref() != Some(name.as_str()) {
            self.message = Some(format!("Press Enter again to delete {name}"));
            self.provider_delete_armed = Some(name);
            return;
        }
        self.ai.delete_named();
        self.message = Some(format!(
            "Deleted {name}; now using {}",
            self.ai.provider_name()
        ));
        self.queue_settings_save();
    }

    /// Queues one write of `settings.json`. A change that arrives while a write
    /// is already queued is saved when that write finishes, so the file ends on
    /// the latest choice.
    fn queue_settings_save(&mut self) {
        if self.settings_save_inflight {
            self.settings_save_pending = true;
            return;
        }
        let Some(dir) = self.appearance.config_dir().map(Path::to_path_buf) else {
            return;
        };
        let file = crate::settings::SettingsFile {
            color_theme: self.appearance.color.id.clone(),
            syntax_theme: self.appearance.syntax.id.clone(),
            editor: self.editor_prefs,
            files: self.file_prefs,
            keybindings: self.key_overrides.clone(),
            lsp: self.appearance.lsp.clone(),
            ai: self.ai.clone(),
        };
        let (path, text) = file.document(&dir);
        self.settings_save_inflight = true;
        self.settings_save_pending = false;
        self.jobs.push(Job::WriteText { path, text });
    }

    fn remember_file(&mut self, path: &Path) {
        let Some(relative) = relative_to(&self.explorer.root, path) else {
            return;
        };
        let text = display_rel(&relative);
        if text.is_empty() {
            return;
        }
        self.recent_files.retain(|item| item != &text);
        self.recent_files.insert(0, text);
        self.recent_files.truncate(32);
    }

    fn ranking_paths(&self) -> Vec<String> {
        let mut paths = self.recent_files.clone();
        for editor in &self.editors {
            for tab in editor.tabs() {
                let Some(path) = tab.path.as_deref() else {
                    continue;
                };
                let Some(relative) = relative_to(&self.explorer.root, path) else {
                    continue;
                };
                let text = display_rel(&relative);
                if !text.is_empty() && !paths.iter().any(|item| item == &text) {
                    paths.push(text);
                }
            }
        }
        paths
    }

    fn active_dir(&self) -> String {
        let Some(path) = self.path() else {
            return String::new();
        };
        let Some(relative) = relative_to(&self.explorer.root, path) else {
            return String::new();
        };
        let text = display_rel(&relative);
        text.rfind('/')
            .map(|index| text[..index].to_string())
            .unwrap_or_default()
    }

    pub fn picker_file(&self, index: u32) -> Option<&IndexedFile> {
        self.file_index.as_ref()?.files.get(index as usize)
    }

    fn open_file_picker(&mut self) {
        self.remember_sidebar();
        self.explorer.blur();
        self.command_bar = None;
        self.find_mode = None;
        self.replace_mode = None;
        self.settings = None;
        self.about = false;
        let cached = self
            .file_index
            .as_ref()
            .is_some_and(|index| self.same_root(&index.root));
        self.file_picker = Some(FilePicker {
            scanning: !cached,
            refreshing: cached,
            truncated: self
                .file_index
                .as_ref()
                .is_some_and(|index| cached && index.truncated),
            ..FilePicker::default()
        });
        if cached {
            self.queue_filter(true);
        }
        self.queue_index();
    }

    fn close_picker(&mut self) {
        if self.file_picker.take().is_none() {
            return;
        }
        self.jobs
            .retain(|job| !matches!(job, Job::FilterFiles { .. }));
        self.restore_sidebar_focus();
    }

    fn handle_picker(&mut self, action: PickerAction) {
        match action {
            PickerAction::Close => self.close_picker(),
            PickerAction::Submit => self.accept_picker(),
            action => {
                let page = picker::list_rows(self.screen_height);
                let edited = self
                    .file_picker
                    .as_mut()
                    .is_some_and(|picker| picker.edit(action, page));
                if edited {
                    self.queue_filter(true);
                }
            }
        }
    }

    fn accept_picker(&mut self) {
        let Some(path) = self.selected_picker_path() else {
            return;
        };
        self.file_picker = None;
        self.prompt_restore_sidebar = false;
        self.jobs
            .retain(|job| !matches!(job, Job::FilterFiles { .. }));
        self.open_path(path);
    }

    fn selected_picker_path(&self) -> Option<PathBuf> {
        let picker = self.file_picker.as_ref()?;
        let row = *picker.rows.get(picker.selected)?;
        let file = self.file_index.as_ref()?.files.get(row as usize)?;
        Some(picker::absolute_path(&self.explorer.root, &file.relative))
    }

    fn queue_index(&mut self) {
        self.index_generation = self.index_generation.wrapping_add(1);
        let generation = self.index_generation;
        let root = self.explorer.root.clone();
        self.jobs
            .retain(|job| !matches!(job, Job::IndexFiles { .. }));
        self.jobs.push(Job::IndexFiles {
            root,
            generation,
            hidden: self.file_prefs.show_hidden,
        });
        let cached = self
            .file_index
            .as_ref()
            .is_some_and(|index| self.same_root(&index.root));
        if let Some(picker) = &mut self.file_picker {
            picker.scanning = !cached && picker.rows.is_empty();
            picker.refreshing = cached || !picker.rows.is_empty();
        }
    }

    fn refresh_picker_index(&mut self) {
        if self.file_picker.is_none() && self.file_index.is_none() {
            return;
        }
        self.queue_index();
    }

    fn queue_filter(&mut self, reset: bool) {
        let ready = self
            .file_index
            .as_ref()
            .is_some_and(|index| self.same_root(&index.root))
            && self.file_picker.is_some();
        if !ready {
            return;
        }
        let preserve = if reset {
            None
        } else {
            let row = self
                .file_picker
                .as_ref()
                .and_then(|picker| picker.rows.get(picker.selected).copied());
            row.and_then(|row| {
                self.file_index.as_ref().and_then(|index| {
                    index
                        .files
                        .get(row as usize)
                        .map(|file| file.relative.clone())
                })
            })
        };
        let files = Arc::clone(&self.file_index.as_ref().unwrap().files);
        let recent = self.ranking_paths();
        let active_dir = self.active_dir();
        let (generation, query) = {
            let picker = self.file_picker.as_mut().unwrap();
            picker.pending_generation = picker.pending_generation.wrapping_add(1);
            picker.preserve = preserve;
            if reset {
                picker.selected = 0;
                picker.scroll = 0;
            }
            (picker.pending_generation, picker.query.clone())
        };
        self.jobs
            .retain(|job| !matches!(job, Job::FilterFiles { .. }));
        self.jobs.push(Job::FilterFiles {
            generation,
            query,
            files,
            recent,
            active_dir,
        });
    }

    fn apply_picker_rows(&mut self, indices: Vec<u32>, total: usize) {
        let preserve = self
            .file_picker
            .as_ref()
            .and_then(|picker| picker.preserve.clone());
        let files = self
            .file_index
            .as_ref()
            .map(|index| Arc::clone(&index.files));
        let page = picker::list_rows(self.screen_height);
        let Some(picker) = &mut self.file_picker else {
            return;
        };
        picker.rows = indices;
        picker.total = total;
        picker.scanning = false;
        picker.refreshing = false;
        if let Some(path) = preserve {
            picker.selected = files
                .as_ref()
                .and_then(|files| {
                    picker.rows.iter().position(|&row| {
                        files
                            .get(row as usize)
                            .is_some_and(|file| file.relative == path)
                    })
                })
                .unwrap_or(0);
        } else {
            picker.selected = 0;
            picker.scroll = 0;
        }
        picker.reveal(page);
    }

    /// `Ctrl+B`: closed → open and focus; open but unfocused → focus; focused → close.
    /// Focus mode stays on; only `focus` again leaves it, so the sidebar stays hidden.
    fn toggle_sidebar(&mut self) {
        if self.focus_mode {
            return;
        }
        if !self.explorer.open {
            self.reveal_sidebar();
            self.explorer.focused = true;
        } else if self.explorer.focused {
            self.explorer.open = false;
            self.explorer.blur();
            self.end_file_mode();
        } else {
            self.explorer.focused = true;
        }
    }

    /// Grow or shrink the open sidebar by one step. A closed sidebar, and focus mode, stay put.
    /// At either limit the status line says so.
    fn resize_sidebar(&mut self, wider: bool) {
        if !self.explorer.open || self.focus_mode {
            return;
        }
        let shown = layout::clamp_sidebar_width(self.screen_width, self.sidebar_width);
        let next = layout::step_sidebar_width(self.screen_width, shown, wider);
        if next == shown {
            self.message = Some(
                if wider {
                    "Sidebar is at its widest"
                } else {
                    "Sidebar is at its narrowest"
                }
                .to_string(),
            );
            return;
        }
        self.sidebar_width = next;
        self.message = None;
    }

    /// Grow or shrink the assistant panel by one row. Only while its prompt is focused.
    /// At either limit the status line says so. The choice lasts until duckx-code quits.
    fn resize_agent(&mut self, taller: bool) {
        if self.focus() != Focus::Agent {
            return;
        }
        let current = self.agent_rows();
        let limit = self.screen_height.saturating_sub(6).max(4);
        let next = if taller {
            current.saturating_add(1)
        } else {
            current.saturating_sub(1)
        };
        let next = next.clamp(4, limit);
        if next == current {
            self.message = Some(
                if taller {
                    "Assistant is at its tallest"
                } else {
                    "Assistant is at its shortest"
                }
                .to_string(),
            );
            return;
        }
        self.agent_height = Some(next);
        self.message = None;
    }

    /// Open the sidebar on the focused file without moving focus. A closed sidebar
    /// opens and keeps the editor focused. Focus mode stays as it is.
    fn reveal_focused_file(&mut self) -> Result<(), String> {
        if self.focus_mode {
            return Ok(());
        }
        let path = self
            .find_tab(self.active_tab_id())
            .and_then(|tab| tab.path.clone())
            .ok_or_else(|| "No file to reveal".to_string())?;
        let rel = self
            .relative_to_root(&path)
            .filter(|rel| !rel.as_os_str().is_empty())
            .ok_or_else(|| "File is not in the explorer".to_string())?;
        if !self.explorer.open {
            self.reveal_sidebar();
        }
        if self.explorer.reveal_file(&rel) {
            self.reveal_file = None;
            return Ok(());
        }
        if self.explorer.loading {
            self.reveal_file = Some(rel);
            return Ok(());
        }
        Err("File is not in the explorer".to_string())
    }

    /// Applies a `reveal` that waited for the tree scan.
    fn finish_reveal_file(&mut self) {
        let Some(path) = self.reveal_file.take() else {
            return;
        };
        if !self.explorer.reveal_file(&path) {
            self.message = Some("File is not in the explorer".to_string());
        }
    }

    /// Selects the entry `new-file` or `new-folder` made, once the scan lists it.
    /// A scan that started before the entry existed keeps the request for its follow-up.
    fn finish_reveal_created(&mut self) {
        let Some(path) = self.reveal_created.take() else {
            return;
        };
        if self.explorer.reveal_entry(&path) {
            return;
        }
        let more = self.tree_scan.as_ref().is_some_and(|scan| scan.dirty);
        if more {
            self.reveal_created = Some(path);
        }
    }

    /// Open the sidebar and queue a scan. A sidebar that is already open is left as-is.
    fn reveal_sidebar(&mut self) {
        if self.explorer.open {
            return;
        }
        self.explorer.open = true;
        self.queue_tree_scan(true);
    }

    /// The folder watcher, after its quiet period, asks for one scan of `root`.
    /// A different folder and a closed sidebar are ignored.
    pub fn note_fs_changed(&mut self, root: &Path) {
        if !self.same_root(root) {
            return;
        }
        self.queue_tree_scan(true);
    }

    /// Queues one tree scan and one git status.
    /// A scan already in the queue is left alone, because it has not read the disk yet.
    /// A scan that is already running remembers one later pass in `tree_scan.dirty`.
    /// `Loading…` is only shown when the tree has no rows yet.
    /// `require_open` skips the scan while the sidebar is closed.
    fn queue_tree_scan(&mut self, require_open: bool) {
        if require_open && !self.explorer.open {
            return;
        }
        let root = self.explorer.root.clone();
        let hidden = self.file_prefs.show_hidden;
        let mut queued = false;
        for job in &mut self.jobs {
            if let Job::ScanTree(path, show) = job
                && crate::session::same_directory(path, &root)
            {
                *show = hidden;
                queued = true;
            }
        }
        if queued {
            return;
        }
        if let Some(scan) = &mut self.tree_scan
            && crate::session::same_directory(&scan.root, &root)
        {
            scan.dirty = true;
            return;
        }
        self.tree_scan = Some(TreeScan {
            root: root.clone(),
            dirty: false,
        });
        if self.explorer.entries().is_empty() {
            self.explorer.loading = true;
        }
        self.jobs.push(Job::ScanTree(root.clone(), hidden));
        let status_queued = self.jobs.iter().any(|job| {
            matches!(job, Job::GitStatus(path) if crate::session::same_directory(path, &root))
        });
        if !status_queued {
            self.jobs.push(Job::GitStatus(root));
        }
    }

    /// Clears the tracker for this scan. `true` when one more scan should run.
    fn take_tree_follow_up(&mut self, root: &Path) -> bool {
        let matches = self
            .tree_scan
            .as_ref()
            .is_some_and(|scan| crate::session::same_directory(&scan.root, root));
        if !matches {
            return false;
        }
        let dirty = self.tree_scan.take().is_some_and(|scan| scan.dirty);
        dirty && self.explorer.open
    }

    /// Open windows for PANE mode and `Ctrl+W` arrows. A closed sidebar is absent.
    /// The assistant panel floats over the bottom of the windows on screen; here it
    /// counts as a strip under them, so Up from it and Down to it line up as before.
    fn focus_surfaces(&self) -> Vec<(Surface, ratatui::layout::Rect)> {
        let area = ratatui::layout::Rect::new(0, 0, self.screen_width, self.screen_height);
        let agent = self.agent_rows();
        let (sidebar, editors) =
            layout::split_above(area, self.explorer.open, 1 + agent, self.sidebar_width);
        let mut surfaces = Vec::new();
        if self.explorer.open && sidebar.width > 0 && sidebar.height > 0 {
            surfaces.push((Surface::Sidebar, sidebar));
        }
        surfaces.extend(
            self.layout
                .place(editors)
                .panes
                .into_iter()
                .filter(|(_, rect)| rect.width > 0 && rect.height > 0)
                .map(|(id, rect)| (Surface::Editor(id), rect)),
        );
        if agent > 0 {
            let y = editors.y.saturating_add(editors.height);
            surfaces.push((
                Surface::Agent,
                ratatui::layout::Rect::new(area.x, y, area.width, agent),
            ));
        }
        surfaces
    }

    /// A cell inside `from`: the text cursor for an editor, the middle of the sidebar.
    fn focus_anchor(
        &self,
        from: Surface,
        surfaces: &[(Surface, ratatui::layout::Rect)],
    ) -> (u16, u16) {
        let Some(rect) = surfaces
            .iter()
            .find(|(surface, _)| *surface == from)
            .map(|(_, rect)| *rect)
        else {
            return (0, 0);
        };
        match from {
            Surface::Sidebar | Surface::Agent => (
                rect.x.saturating_add(rect.width / 2),
                rect.y.saturating_add(rect.height / 2),
            ),
            Surface::Editor(id) => {
                let tab = self.editor(id).tab();
                let (line, col) = tab.buffer.cursor_line_col();
                let row = line.saturating_sub(tab.view.scroll_y) as u16;
                let col = col.saturating_sub(tab.view.scroll_x) as u16;
                let gutter =
                    (tab.buffer.len_lines().to_string().len().max(3) as u16 + 2).min(rect.width);
                (
                    rect.x.saturating_add(gutter).saturating_add(col),
                    rect.y
                        .saturating_add(layout::text_row_offset(rect.height))
                        .saturating_add(row),
                )
            }
        }
    }

    /// The surface that has focus now.
    fn focused_surface(&self) -> Surface {
        if self.agent.open && self.agent.focused {
            Surface::Agent
        } else if self.explorer.open && self.explorer.focused {
            Surface::Sidebar
        } else {
            Surface::Editor(self.active)
        }
    }

    /// The window on `direction`'s side of `from`, along the cursor's row or column.
    fn surface_beside(&self, from: Surface, direction: PaneDirection) -> Option<Surface> {
        let surfaces = self.focus_surfaces();
        let anchor = self.focus_anchor(from, &surfaces);
        layout::adjacent_surface(&surfaces, from, anchor, direction)
    }

    /// Moves along the cursor's row or column to the nearest open window on that
    /// side. A closed sidebar is not a destination and is not opened.
    fn focus_adjacent(&mut self, direction: PaneDirection) {
        let Some(next) = self.surface_beside(self.focused_surface(), direction) else {
            return;
        };
        self.focus_surface(next);
    }

    /// `Ctrl+W`: PANE mode starts on the focused window. Pressed again, it confirms.
    fn start_pane_select(&mut self) {
        if self.pane_select.is_some() {
            self.handle_pane_select(PaneSelectAction::Confirm);
            return;
        }
        self.dismiss_lsp_popups();
        let origin = self.focused_surface();
        self.pane_select = Some(PaneSelect {
            origin,
            candidate: origin,
        });
    }

    fn handle_pane_select(&mut self, action: PaneSelectAction) {
        let Some(mut select) = self.pane_select else {
            return;
        };
        if !self.surface_exists(select.candidate) {
            select.candidate = select.origin;
        }
        match action {
            PaneSelectAction::Move(direction) => {
                if let Some(next) = self.surface_beside(select.candidate, direction)
                    && !(next == Surface::Sidebar && self.focus_mode)
                {
                    select.candidate = next;
                }
                self.pane_select = Some(select);
            }
            PaneSelectAction::Confirm => {
                self.pane_select = None;
                if select.candidate != select.origin && self.surface_exists(select.candidate) {
                    self.focus_surface(select.candidate);
                }
            }
            PaneSelectAction::Cancel => self.pane_select = None,
        }
    }

    /// The window PANE mode highlights, when it is still on screen.
    pub fn pane_candidate(&self) -> Option<Surface> {
        let select = self.pane_select?;
        Some(if self.surface_exists(select.candidate) {
            select.candidate
        } else {
            select.origin
        })
    }

    fn surface_exists(&self, surface: Surface) -> bool {
        self.focus_surfaces()
            .iter()
            .any(|(present, _)| *present == surface)
    }

    fn focus_surface(&mut self, next: Surface) {
        match next {
            Surface::Sidebar if self.focus_mode => {}
            Surface::Sidebar => {
                self.agent.focused = false;
                self.explorer.focused = true;
            }
            Surface::Editor(id) => {
                self.agent.focused = false;
                self.active = id;
                self.explorer.blur();
                self.end_file_mode();
            }
            Surface::Agent => {
                self.agent.focused = true;
                self.explorer.blur();
                self.end_file_mode();
            }
        }
    }

    fn split(&mut self, axis: Axis) {
        let id = EditorId(self.next_id);
        self.next_id += 1;
        let buffer = self.style_buffer(Buffer::new());
        let tab = self.alloc_tab(buffer, None);
        self.editors.push(fresh_editor(id, tab));
        self.layout =
            std::mem::replace(&mut self.layout, Layout::Leaf(id)).split(self.active, axis, id);
        self.active = id;
        self.explorer.blur();
        self.end_file_mode();
    }

    fn close_active(&mut self) -> Result<(), String> {
        let closed_pane = self.active;
        if self.editor(closed_pane).tabs.len() > 1 {
            let index = self.editor(closed_pane).active;
            let removed = self.editor(closed_pane).tabs[index].id;
            let editor = self.editor_mut(closed_pane).expect("pane");
            editor.tabs.remove(index);
            editor.active = index.min(editor.tabs.len() - 1);
            self.quit_skipped.retain(|id| *id != removed);
            self.explorer.blur();
            self.end_file_mode();
            return Ok(());
        }
        let closed = closed_pane;
        let Some(next) = self.layout.focus_after_close(closed) else {
            self.blank_editor(closed);
            self.explorer.blur();
            self.end_file_mode();
            return Ok(());
        };
        let current = std::mem::replace(&mut self.layout, Layout::Leaf(next));
        match current.close(closed) {
            Ok(layout) => self.layout = layout,
            Err(layout) => {
                self.layout = layout;
                return Err("Cannot close the last editor window".to_string());
            }
        }
        let dropped: Vec<TabId> = self.editor(closed).tabs.iter().map(|tab| tab.id).collect();
        self.editors.retain(|editor| editor.id != closed);
        self.quit_skipped.retain(|id| !dropped.contains(id));
        self.active = next;
        self.explorer.blur();
        self.end_file_mode();
        Ok(())
    }

    /// The last window stays on screen as an empty untitled page so typing still has a buffer.
    fn blank_editor(&mut self, id: EditorId) {
        let kept = self
            .editors
            .iter()
            .find(|editor| editor.id == id)
            .map(|editor| {
                let tab = editor.tab();
                (
                    tab.view.width,
                    tab.view.height,
                    tab.epoch.wrapping_add(1),
                    tab.load_generation.wrapping_add(1),
                    tab.id,
                )
            });
        let Some((width, height, epoch, load_generation, tab_id)) = kept else {
            return;
        };
        let buffer = self.style_buffer(Buffer::new());
        let Some(editor) = self.editor_mut(id) else {
            return;
        };
        let tab = editor.tab_mut();
        *tab = fresh_tab(tab_id, buffer, None);
        tab.view.resize(width as u16, height as u16);
        tab.epoch = epoch;
        tab.load_generation = load_generation;
    }

    fn alloc_tab(&mut self, buffer: Buffer, path: Option<PathBuf>) -> Tab {
        let id = TabId(self.next_tab);
        self.next_tab += 1;
        fresh_tab(id, buffer, path)
    }

    fn push_tab(&mut self, pane: EditorId) -> TabId {
        let buffer = self.style_buffer(Buffer::new());
        let tab = self.alloc_tab(buffer, None);
        let id = tab.id;
        let editor = self.editor_mut(pane).expect("pane");
        editor.tabs.push(tab);
        editor.active = editor.tabs.len() - 1;
        id
    }

    fn cycle_tab(&mut self, next: bool) {
        let editor = self.active_editor_mut();
        let len = editor.tabs.len();
        if len < 2 {
            return;
        }
        let delta = if next { 1 } else { -1 };
        editor.active = (editor.active as isize + delta).rem_euclid(len as isize) as usize;
    }

    fn focus_tab(&mut self, id: TabId) -> bool {
        let found = self.editors.iter_mut().find_map(|editor| {
            let index = editor.tabs.iter().position(|tab| tab.id == id)?;
            editor.active = index;
            Some(editor.id)
        });
        if let Some(pane) = found {
            self.active = pane;
            true
        } else {
            false
        }
    }

    fn handle_sidebar(&mut self, action: SidebarAction) {
        if self.file_find.is_some()
            && matches!(
                action,
                SidebarAction::FilterInsert(_) | SidebarAction::FilterBackspace
            )
        {
            return;
        }
        if matches!(action, SidebarAction::Escape) && self.file_find.is_some() {
            self.exit_file_find();
            return;
        }
        if matches!(action, SidebarAction::Activate) {
            if let Some(path) = self.explorer.activate() {
                let path = self.explorer.root.join(path);
                let query = self.file_find.as_ref().map(|search| search.query.clone());
                let already = query.is_some() && self.tab_with_path(&path).is_some();
                if let Some(query) = query.clone()
                    && !already
                {
                    self.reveal_find = Some((path.clone(), query));
                }
                self.open_path(path);
                if already && let Some(query) = query {
                    self.open_find_mode(&query);
                }
            }
            return;
        }
        if matches!(action, SidebarAction::Mark) {
            if let Err(message) = self.commit_marks() {
                self.message = Some(message);
            }
            return;
        }
        if matches!(action, SidebarAction::ExitSelect) {
            self.end_file_mode();
            self.message = Some("Exited FILE".to_string());
            return;
        }
        if matches!(action, SidebarAction::EnterSelect) {
            self.enter_select();
            return;
        }
        if matches!(action, SidebarAction::StartFilter) {
            self.explorer.start_filter();
            return;
        }
        let explorer = &mut self.explorer;
        let page = explorer.height.max(1) as isize;
        match action {
            SidebarAction::Up { extend } => explorer.move_selection(-1, extend),
            SidebarAction::Down { extend } => explorer.move_selection(1, extend),
            SidebarAction::PageUp { extend } => explorer.move_selection(-page, extend),
            SidebarAction::PageDown { extend } => explorer.move_selection(page, extend),
            SidebarAction::First { extend } => explorer.select_first(extend),
            SidebarAction::Last { extend } => explorer.select_last(extend),
            SidebarAction::Expand { extend } => explorer.expand(extend),
            SidebarAction::Collapse { extend } => explorer.collapse(extend),
            SidebarAction::Activate => {}
            SidebarAction::FilterInsert(text) => explorer.insert_filter(&text),
            SidebarAction::FilterBackspace => explorer.pop_filter(),
            SidebarAction::StartFilter => explorer.start_filter(),
            SidebarAction::EnterSelect => {}
            SidebarAction::Escape if explorer.filter_editing || !explorer.filter.is_empty() => {
                explorer.clear_filter()
            }
            SidebarAction::Escape => explorer.blur(),
            SidebarAction::Mark | SidebarAction::ExitSelect => {}
        }
    }

    pub fn handle(&mut self, action: SemanticAction) {
        if action != SemanticAction::Dismiss {
            self.idle_esc = None;
        }
        // `None` while Modeless is on: modal editing then changes nothing below.
        let modal = self.modal_before(&action);
        if self.preview_focused() {
            self.message = None;
            if self.handle_preview_action(&action) {
                self.modal_after(modal);
                return;
            }
        }
        match modal {
            Some(mut before) => {
                before.set_line_motion(self.visual_line_motion(&action));
                if !before.line_motion() {
                    self.handle_inner(action);
                }
                self.prune_previews();
                self.sync_show_hidden();
                self.settle_settings_row();
                self.modal_after(Some(before));
            }
            None => {
                self.handle_inner(action);
                self.prune_previews();
                self.sync_show_hidden();
                self.settle_settings_row();
                self.modal_after(None);
            }
        }
    }

    /// Show hidden files changed (Settings, `hidden`, or a reloaded settings file):
    /// rescan the tree in place, keeping expanded folders, and drop the file index so
    /// the picker and `@` mentions walk again.
    fn sync_show_hidden(&mut self) {
        let show = self.file_prefs.show_hidden;
        if self.hidden_applied == show {
            return;
        }
        self.hidden_applied = show;
        self.file_index = None;
        self.index_generation = self.index_generation.wrapping_add(1);
        if self.file_picker.is_some() {
            self.queue_index();
        }
        if self.explorer.open || !self.explorer.entries().is_empty() {
            self.queue_tree_scan(false);
        }
    }

    /// `Esc` in the editor: leave the snippet and close LSP popups. When there was
    /// nothing to close, a second such `Esc` within [`DOUBLE_ESC_WINDOW`] opens the
    /// Command Bar (Settings → Editor → Double Esc opens Command Bar). An `Esc` that
    /// closed something never counts as the first press.
    pub(crate) fn dismiss_at(&mut self, now: std::time::Instant) {
        let closed_something = self.nav.snippet.is_some()
            || self.nav.hover.is_some()
            || self.completion_view().is_some()
            || self.action_view().is_some()
            || self.reference_view().is_some();
        self.clear_snippet();
        self.dismiss_lsp_popups();
        let first = self.idle_esc.take();
        if closed_something
            || !self.editor_prefs.double_esc_command_bar
            || self.agent.pending.is_some()
        {
            return;
        }
        let quick = first
            .and_then(|first| now.checked_duration_since(first))
            .is_some_and(|gap| gap <= DOUBLE_ESC_WINDOW);
        if quick {
            self.open_command_bar();
        } else {
            self.idle_esc = Some(now);
        }
    }

    /// A key press that no binding took (an unbound `Alt` chord, say) still sits
    /// between two `Esc` presses, so they are not a double `Esc`.
    pub fn note_unrouted(&mut self, event: &crossterm::event::Event) {
        if let crossterm::event::Event::Key(key) = event
            && key.kind != crossterm::event::KeyEventKind::Release
        {
            self.idle_esc = None;
        }
    }

    /// `double-esc`: flip Double Esc opens Command Bar and save it.
    fn toggle_double_esc(&mut self) {
        self.editor_prefs.double_esc_command_bar = !self.editor_prefs.double_esc_command_bar;
        self.idle_esc = None;
        self.queue_settings_save();
        self.message = Some(format!(
            "Double Esc opens Command Bar {}",
            if self.editor_prefs.double_esc_command_bar {
                "on"
            } else {
                "off"
            }
        ));
    }

    /// `edge-margin-size`: with no argument, show the edge margin's size on each
    /// side; with `top bottom left right` (0 to 5 each), set them and save.
    fn set_edge_margin_size(&mut self, arg: Option<&str>) -> Result<(), String> {
        let prefs = &mut self.editor_prefs;
        let text = arg.unwrap_or("").trim();
        if !text.is_empty() {
            let parts: Vec<&str> = text.split_whitespace().collect();
            let usage = "Usage: edge-margin-size <top> <bottom> <left> <right>, each 0 to 5";
            if parts.len() != 4 {
                return Err(format!(
                    "{usage} (got {} value{})",
                    parts.len(),
                    if parts.len() == 1 { "" } else { "s" }
                ));
            }
            let mut sizes = [0u16; 4];
            for (slot, part) in sizes.iter_mut().zip(&parts) {
                *slot = part
                    .parse::<u16>()
                    .ok()
                    .filter(|cells| *cells <= crate::ui::EDGE_MARGIN_MAX)
                    .ok_or_else(|| format!("Invalid edge margin size: {part} (0 to 5)"))?;
            }
            [
                prefs.edge_margin_top,
                prefs.edge_margin_bottom,
                prefs.edge_margin_left,
                prefs.edge_margin_right,
            ] = sizes;
            self.queue_settings_save();
        }
        let prefs = &self.editor_prefs;
        self.message = Some(format!(
            "Edge margin {} (top {} bottom {} left {} right {})",
            if prefs.edge_margin { "on" } else { "off" },
            prefs.edge_margin_top,
            prefs.edge_margin_bottom,
            prefs.edge_margin_left,
            prefs.edge_margin_right
        ));
        Ok(())
    }

    /// `edge-margin`: flip Edge margin (Settings → Appearance) and save it.
    fn toggle_edge_margin(&mut self) {
        self.editor_prefs.edge_margin = !self.editor_prefs.edge_margin;
        self.queue_settings_save();
        self.message = Some(format!(
            "Edge margin {}",
            if self.editor_prefs.edge_margin {
                "on"
            } else {
                "off"
            }
        ));
    }

    /// `bracket-match` / `bracket-colors`: flip the Editor setting and save it.
    fn toggle_bracket_pref(&mut self, colors: bool) {
        let (on, what) = if colors {
            self.editor_prefs.colorize_brackets = !self.editor_prefs.colorize_brackets;
            (self.editor_prefs.colorize_brackets, "Bracket pair colors")
        } else {
            self.editor_prefs.match_brackets = !self.editor_prefs.match_brackets;
            (self.editor_prefs.match_brackets, "Bracket matching")
        };
        self.queue_settings_save();
        self.message = Some(format!("{what} {}", if on { "on" } else { "off" }));
    }

    /// `hidden`: flip Show hidden files and save it.
    fn toggle_hidden(&mut self) {
        self.file_prefs.show_hidden = !self.file_prefs.show_hidden;
        self.queue_settings_save();
        self.message = Some(
            if self.file_prefs.show_hidden {
                "Showing hidden files"
            } else {
                "Hidden files are hidden"
            }
            .to_string(),
        );
    }

    fn handle_inner(&mut self, action: SemanticAction) {
        self.message = None;
        match action {
            SemanticAction::Move { movement, extend } => {
                self.dismiss_lsp_popups();
                self.clear_snippet();
                self.collapse_insert_selection(extend);
                self.buffer_mut().move_cursor(movement, extend);
            }
            SemanticAction::PageUp { extend } => {
                self.dismiss_lsp_popups();
                self.clear_snippet();
                self.collapse_insert_selection(extend);
                self.page(false, extend);
            }
            SemanticAction::PageDown { extend } => {
                self.dismiss_lsp_popups();
                self.clear_snippet();
                self.collapse_insert_selection(extend);
                self.page(true, extend);
            }
            SemanticAction::InsertChar(c) if self.closer_dedent(c) => self.note_typed(Some(c)),
            SemanticAction::InsertChar(c) => {
                self.buffer_mut().resolve_sticky();
                let selection = self.buffer().selection();
                let before = self.buffer().rope().len_chars();
                self.edit(|buffer| buffer.insert_char(c));
                let after = self.buffer().rope().len_chars();
                if after != before {
                    let removed = selection.to() - selection.from();
                    let pos = if selection.is_empty() {
                        selection.head
                    } else {
                        selection.from()
                    };
                    self.shift_snippet(pos, removed, 1);
                }
                self.note_typed(Some(c));
            }
            SemanticAction::InsertNewline => {
                self.dismiss_lsp_popups();
                self.clear_snippet();
                if self.editor_prefs.auto_indent {
                    self.buffer_mut().resolve_sticky();
                    let edit = self.enter_edit();
                    self.edit(|buffer| buffer.apply_indent_edit(edit));
                } else {
                    self.edit(|buffer| buffer.insert_newline());
                }
            }
            SemanticAction::InsertText(text) => {
                self.dismiss_lsp_popups();
                self.clear_snippet();
                self.edit(|buffer| buffer.insert_text(&text));
            }
            SemanticAction::DeleteBackward => {
                self.buffer_mut().resolve_sticky();
                let selection = self.buffer().selection();
                let before = self.buffer().rope().len_chars();
                self.edit(|buffer| buffer.delete_backward());
                let after = self.buffer().rope().len_chars();
                if after != before {
                    if selection.is_empty() {
                        self.shift_snippet(selection.head.saturating_sub(1), 1, 0);
                    } else {
                        self.shift_snippet(selection.from(), selection.to() - selection.from(), 0);
                    }
                }
                self.note_typed(None);
            }
            SemanticAction::DeleteForward => {
                self.buffer_mut().resolve_sticky();
                let selection = self.buffer().selection();
                let before = self.buffer().rope().len_chars();
                self.edit(|buffer| buffer.delete_forward());
                let after = self.buffer().rope().len_chars();
                if after != before {
                    let removed = if selection.is_empty() {
                        1
                    } else {
                        selection.to() - selection.from()
                    };
                    self.shift_snippet(selection.from(), removed, 0);
                }
                self.note_typed(None);
            }
            SemanticAction::Indent => {
                if self.snippet_jump(true) {
                    return;
                }
                self.dismiss_lsp_popups();
                self.edit(|buffer| buffer.indent());
            }
            SemanticAction::Outdent => {
                if self.snippet_jump(false) {
                    return;
                }
                self.dismiss_lsp_popups();
                self.edit(|buffer| buffer.outdent());
            }
            SemanticAction::Dismiss => self.dismiss_at(std::time::Instant::now()),
            SemanticAction::SelectAll => {
                self.dismiss_lsp_popups();
                self.buffer_mut().select_all();
            }
            SemanticAction::Deselect => self.deselect(),
            SemanticAction::Undo => {
                self.dismiss_lsp_popups();
                self.edit(|buffer| {
                    buffer.undo();
                });
            }
            SemanticAction::Redo => {
                self.dismiss_lsp_popups();
                self.edit(|buffer| {
                    buffer.redo();
                });
            }
            SemanticAction::Save => {
                if let Err(message) = self.save_focused(None, None) {
                    self.message = Some(message);
                }
            }
            SemanticAction::Copy => {
                if let Err(message) = self.copy() {
                    self.message = Some(message);
                }
            }
            SemanticAction::Cut => {
                if let Err(message) = self.cut() {
                    self.message = Some(message);
                }
            }
            SemanticAction::Paste => {
                self.dismiss_lsp_popups();
                if let Err(message) = self.paste() {
                    self.message = Some(message);
                }
            }
            SemanticAction::OpenCommandBar => {
                if self.agent.pending.is_some() {
                    self.toggle_pending_allow();
                    return;
                }
                self.dismiss_lsp_popups();
                self.open_command_bar();
            }
            SemanticAction::OpenFilePicker => {
                self.dismiss_lsp_popups();
                self.open_file_picker();
            }
            SemanticAction::Picker(action) => self.handle_picker(action),
            SemanticAction::StartFind => {
                self.dismiss_lsp_popups();
                self.open_find_mode("");
            }
            SemanticAction::Find(action) => self.handle_find(action),
            SemanticAction::StartReplace => {
                self.dismiss_lsp_popups();
                self.open_replace_mode("");
            }
            SemanticAction::Replace(action) => self.handle_replace(action),
            SemanticAction::FindNext => {
                if let Err(message) = self.find_adjacent(true) {
                    self.message = Some(message);
                }
            }
            SemanticAction::FindPrevious => {
                if let Err(message) = self.find_adjacent(false) {
                    self.message = Some(message);
                }
            }
            SemanticAction::CommandBar(action) => self.handle_command_bar(action),
            SemanticAction::ToggleSidebar => self.toggle_sidebar(),
            SemanticAction::ResizeSidebar { wider } => self.resize_sidebar(wider),
            SemanticAction::ResizeAgent { taller } => self.resize_agent(taller),
            SemanticAction::Sidebar(action) => self.handle_sidebar(action),
            SemanticAction::FocusAdjacent(direction) => self.focus_adjacent(direction),
            SemanticAction::FocusPrefix => self.start_pane_select(),
            SemanticAction::PaneSelect(action) => self.handle_pane_select(action),
            SemanticAction::CycleTab { next } => self.cycle_tab(next),
            SemanticAction::GotoDiagnostic { next } => {
                self.dismiss_lsp_popups();
                self.goto_diagnostic(next);
            }
            SemanticAction::Hover => self.show_hover(),
            SemanticAction::GotoDefinition => self.goto_definition(),
            SemanticAction::GotoReferences => self.goto_references(),
            SemanticAction::MatchBracket { extend } => self.match_bracket(extend),
            SemanticAction::SelectInsideQuotes => self.select_inside_quotes(),
            SemanticAction::Complete => self.complete_now(),
            SemanticAction::MoveLine { down } => {
                self.clear_snippet();
                if !self.buffer_mut().move_block(down) {
                    self.message = Some("The line is already at the edge".to_string());
                }
            }
            SemanticAction::DeleteLine => {
                self.clear_snippet();
                self.edit(|buffer| buffer.delete_lines());
            }
            SemanticAction::DuplicateLine { down } => {
                self.clear_snippet();
                self.edit(|buffer| buffer.duplicate_block(down));
            }
            SemanticAction::ToggleComment => self.toggle_comment(),
            SemanticAction::StartRename => self.start_rename(),
            SemanticAction::Format => self.format_document(),
            SemanticAction::CodeAction => self.code_action(),
            SemanticAction::JumpBack => self.jump_back(),
            SemanticAction::JumpForward => self.jump_forward(),
            SemanticAction::ConvertKeyboard => self.convert_keyboard(),
            SemanticAction::LayoutMenu(action) => self.handle_layout_menu(action),
            SemanticAction::Completion(action) if self.nav.references.is_some() => match action {
                CompletionAction::Prev => self.move_reference(false),
                CompletionAction::Next => self.move_reference(true),
                CompletionAction::Accept => self.accept_reference(),
                CompletionAction::Close => self.close_references(),
            },
            SemanticAction::Completion(action) if self.nav.actions.is_some() => match action {
                CompletionAction::Prev => self.move_action(false),
                CompletionAction::Next => self.move_action(true),
                CompletionAction::Accept => self.accept_action(),
                CompletionAction::Close => self.nav.actions = None,
            },
            SemanticAction::Completion(CompletionAction::Prev) => self.completion_move(false),
            SemanticAction::Completion(CompletionAction::Next) => self.completion_move(true),
            SemanticAction::Completion(CompletionAction::Accept) => self.accept_completion(),
            SemanticAction::Completion(CompletionAction::Close) => self.close_completion(),
            SemanticAction::Quit => self.request_quit(),
            SemanticAction::Prompt(action) => self.handle_prompt(action),
            SemanticAction::Settings(action) => self.handle_settings(action),
            SemanticAction::CloseAbout => self.about = false,
            SemanticAction::PreviewSide(action) => self.handle_preview_side(action),
            SemanticAction::ToggleAgent => self.toggle_agent(),
            SemanticAction::Agent(action) => self.handle_agent_input(action),
            SemanticAction::Modal(action) => self.handle_modal(action),
        }
    }

    fn handle_settings(&mut self, action: SettingsAction) {
        if !matches!(action, SettingsAction::Reset) {
            // A second `Delete` must follow the first straight away.
            self.server_delete_armed = None;
        }
        if matches!(action, SettingsAction::Reset) {
            self.reset_highlighted();
            return;
        }
        if let SettingsAction::Assign(token) = &action {
            self.assign_highlighted(token);
            return;
        }
        if self.settings.as_ref().is_some_and(|page| page.capture) {
            if matches!(action, SettingsAction::Back) {
                if let Some(page) = self.settings.as_mut() {
                    page.capture = false;
                }
            }
            return;
        }
        if self
            .settings
            .as_ref()
            .is_some_and(|page| page.text.is_some())
        {
            self.edit_text_setting(action);
            return;
        }
        if self
            .settings
            .as_ref()
            .is_some_and(|page| page.menu.is_some())
        {
            self.handle_choice_menu(action);
            return;
        }
        let highlighted = self.settings.as_ref().and_then(|page| {
            page.inside
                .then(|| page.section().items.get(page.row).map(|item| item.id))
                .flatten()
        });
        if let Some(crate::settings::SettingId::LspServer(row)) = highlighted {
            match action {
                SettingsAction::Enter => return self.toggle_server_row(row),
                SettingsAction::Restart => return self.restart_server_row(row),
                SettingsAction::Edit => return self.edit_server_row(row),
                _ => {}
            }
        }
        if matches!(action, SettingsAction::Restart | SettingsAction::Edit) {
            return;
        }
        let opens_menu = highlighted.filter(|_| matches!(action, SettingsAction::Enter));
        if let Some(crate::settings::SettingId::Binding(_)) = opens_menu {
            if let Some(page) = self.settings.as_mut() {
                page.capture = true;
            }
            return;
        }
        let armed = self.provider_delete_armed.take();
        if let Some(crate::settings::SettingId::AiProviderDelete) = opens_menu {
            self.delete_named_provider(armed);
            return;
        }
        if let Some(crate::settings::SettingId::AiProviderKind) = opens_menu
            && self.ai.active_named().is_none()
        {
            self.message = Some("Only for a named provider. Add one first".to_string());
            return;
        }
        if let Some(crate::settings::SettingId::AiDetected) = opens_menu {
            self.forget_detected();
            return;
        }
        if let Some(crate::settings::SettingId::AiModelTools) = opens_menu
            && self.ai.model_key().is_none()
        {
            self.message = Some("Set a model first".to_string());
            return;
        }
        if let Some(crate::settings::SettingId::AiClearRecent) = opens_menu {
            let count = self.ai.recent.len();
            self.ai.reset(crate::settings::SettingId::AiClearRecent);
            self.message = Some(match count {
                0 => "No recent servers or models".to_string(),
                1 => "Forgot 1 recent value".to_string(),
                n => format!("Forgot {n} recent values"),
            });
            if count > 0 {
                self.queue_settings_save();
            }
            return;
        }
        if let Some(id) = opens_menu.filter(|id| crate::settings::is_text_row(*id)) {
            self.begin_text_setting(id);
            return;
        }
        if let Some(id) = opens_menu {
            self.open_choice_menu(id);
            return;
        }
        let Some(mut page) = self.settings.take() else {
            return;
        };
        let visible = |id| self.setting_visible(id);
        let close = match action {
            SettingsAction::Up => {
                page.move_cursor(-1, visible);
                false
            }
            SettingsAction::Down => {
                page.move_cursor(1, visible);
                false
            }
            SettingsAction::Enter => {
                page.enter(visible);
                false
            }
            SettingsAction::Back => page.back(),
            SettingsAction::First => {
                page.first(visible);
                false
            }
            SettingsAction::Last => {
                page.last(visible);
                false
            }
            SettingsAction::Reset
            | SettingsAction::Assign(_)
            | SettingsAction::Restart
            | SettingsAction::Edit => false,
            SettingsAction::Insert(_)
            | SettingsAction::DeleteChar
            | SettingsAction::DeleteForward
            | SettingsAction::DeleteWordBack
            | SettingsAction::Cursor(_) => false,
        };
        if !close {
            self.settings = Some(page);
        }
    }

    /// Whether a settings row is shown. Rows that do not apply are hidden (R5).
    pub fn setting_visible(&self, id: crate::settings::SettingId) -> bool {
        self.ai.visible(id) && self.appearance.lsp.visible(id) && self.server_field_visible(id)
    }

    /// Keeps the settings highlight on a shown row after a change hid it.
    fn settle_settings_row(&mut self) {
        if let Some(mut page) = self.settings.take() {
            page.settle(|id| self.setting_visible(id));
            self.settings = Some(page);
        }
    }

    fn open_choice_menu(&mut self, id: crate::settings::SettingId) {
        let Some((index, origin, count)) = self.choice_state(id) else {
            return;
        };
        if count == 0 {
            return;
        }
        if let Some(page) = self.settings.as_mut() {
            page.menu = Some(crate::settings::ChoiceMenu::new(index, origin));
        }
    }

    /// `Up` / `Down` preview a theme. `Enter` keeps it and saves. `Back` restores
    /// the theme that was selected when the list opened.
    fn handle_choice_menu(&mut self, action: SettingsAction) {
        let (id, index, origin) = {
            let Some(page) = self.settings.as_ref() else {
                return;
            };
            let Some(menu) = page.menu.as_ref() else {
                return;
            };
            let Some(item) = page.section().items.get(page.row) else {
                return;
            };
            (item.id, menu.index, menu.origin().to_string())
        };
        let len = self.choice_state(id).map(|(_, _, len)| len).unwrap_or(0);
        if len == 0 {
            if let Some(page) = self.settings.as_mut() {
                page.menu = None;
            }
            return;
        }
        match action {
            SettingsAction::Up => self.preview_choice(id, wrap_index(index, len, -1)),
            SettingsAction::Down => self.preview_choice(id, wrap_index(index, len, 1)),
            SettingsAction::First => self.preview_choice(id, 0),
            SettingsAction::Last => self.preview_choice(id, len - 1),
            SettingsAction::Enter => {
                let current = self.current_choice_id(id);
                if let Some(page) = self.settings.as_mut() {
                    page.menu = None;
                }
                if current != origin {
                    self.queue_settings_save();
                    self.lsp_prefs_dirty = true;
                }
            }
            SettingsAction::Back => {
                self.restore_choice(id, &origin);
                if let Some(page) = self.settings.as_mut() {
                    page.menu = None;
                }
            }
            SettingsAction::Reset
            | SettingsAction::Assign(_)
            | SettingsAction::Restart
            | SettingsAction::Edit => {}
            SettingsAction::Insert(_)
            | SettingsAction::DeleteChar
            | SettingsAction::DeleteForward
            | SettingsAction::DeleteWordBack
            | SettingsAction::Cursor(_) => {}
        }
    }

    fn edit_text_setting(&mut self, action: SettingsAction) {
        match action {
            SettingsAction::Up => return self.move_pick(-1),
            SettingsAction::Down => return self.move_pick(1),
            SettingsAction::DeleteForward if self.forget_pick() => return,
            _ => {}
        }
        let typed = matches!(
            action,
            SettingsAction::Insert(_)
                | SettingsAction::DeleteChar
                | SettingsAction::DeleteForward
                | SettingsAction::DeleteWordBack
        );
        self.edit_draft_text(action);
        if typed && let Some(draft) = self.settings.as_mut().and_then(|page| page.text.as_mut()) {
            draft.filter = draft.value().to_string();
            draft.pick = None;
        }
    }

    /// The row being typed, when it keeps a list of recent values.
    pub(crate) fn draft_row(&self) -> Option<crate::settings::SettingId> {
        let page = self.settings.as_ref()?;
        page.text.as_ref()?;
        let id = page.section().items.get(page.row)?.id;
        matches!(
            id,
            crate::settings::SettingId::AiServer | crate::settings::SettingId::AiModel
        )
        .then_some(id)
    }

    /// Entries in the list under the row being typed: recent values, then for the
    /// Model row the models the server listed. Filtered by what was typed.
    pub fn draft_picks(&self) -> Vec<(String, crate::settings::PickSource)> {
        let Some(id) = self.draft_row() else {
            return Vec::new();
        };
        let filter = self
            .settings
            .as_ref()
            .and_then(|page| page.text.as_ref())
            .map(|draft| draft.filter.clone())
            .unwrap_or_default();
        let listed: &[String] = match (&self.listed_models, id) {
            (Some((url, names)), crate::settings::SettingId::AiModel)
                if *url
                    == crate::agent::models_url(
                        &self.ai.endpoint(),
                        self.ai.provider == crate::settings::AiProvider::Ollama,
                    ) =>
            {
                names
            }
            _ => &[],
        };
        crate::settings::pick_list(
            self.ai.recent_for(id),
            &self.ai.seeds_for(id),
            listed,
            &filter,
        )
    }

    /// A line under the Model list about the server's models: still loading, or
    /// why they could not be listed. Empty otherwise.
    pub fn draft_note(&self) -> String {
        if self.draft_row() != Some(crate::settings::SettingId::AiModel) {
            return String::new();
        }
        let url = crate::agent::models_url(
            &self.ai.endpoint(),
            self.ai.provider == crate::settings::AiProvider::Ollama,
        );
        if self.settings_models_pending.as_deref() == Some(url.as_str()) {
            return format!("loading models from {}…", self.ai.endpoint());
        }
        match &self.listed_models_error {
            Some((failed, err)) if *failed == url => format!("server list unavailable: {err}"),
            _ => String::new(),
        }
    }

    /// `Up` / `Down` while typing Server or Model: walk the list and put the entry in the row.
    fn move_pick(&mut self, delta: isize) {
        let picks = self.draft_picks();
        let Some(draft) = self.settings.as_mut().and_then(|page| page.text.as_mut()) else {
            return;
        };
        if picks.is_empty() {
            return;
        }
        let len = picks.len() as isize;
        let next = match draft.pick {
            None if delta > 0 => Some(0),
            None => Some(picks.len() - 1),
            // Up from the first entry goes back to what was typed.
            Some(0) if delta < 0 => None,
            Some(at) if at as isize + delta >= len => None,
            Some(at) => Some((at as isize + delta) as usize),
        };
        draft.pick = next;
        let value = match next {
            Some(at) => picks[at].0.clone(),
            None => draft.filter.clone(),
        };
        draft.input.set(value);
    }

    /// `Delete` on a highlighted recent entry forgets it. False when no entry is
    /// highlighted, so `Delete` edits the text instead.
    fn forget_pick(&mut self) -> bool {
        let Some(id) = self.draft_row() else {
            return false;
        };
        let picks = self.draft_picks();
        let Some(at) = self
            .settings
            .as_ref()
            .and_then(|page| page.text.as_ref())
            .and_then(|draft| draft.pick)
        else {
            return false;
        };
        let Some((value, source)) = picks.get(at).cloned() else {
            return false;
        };
        if source != crate::settings::PickSource::Recent {
            // The server lists it, or it is the saved value or the default:
            // there is nothing remembered to forget.
            self.message = Some("Only recent values can be forgotten".to_string());
            return true;
        }
        if !self.ai.forget_recent(id, &value) {
            return false;
        }
        self.message = Some(format!("Forgot {value}"));
        self.queue_settings_save();
        // Stay on the same place in the shorter list, or go back to what was typed.
        let picks = self.draft_picks();
        if let Some(draft) = self.settings.as_mut().and_then(|page| page.text.as_mut()) {
            draft.pick = (!picks.is_empty()).then(|| at.min(picks.len() - 1));
            let value = match draft.pick {
                Some(at) => picks[at].0.clone(),
                None => draft.filter.clone(),
            };
            draft.input.set(value);
        }
        true
    }

    fn edit_draft_text(&mut self, action: SettingsAction) {
        let Some(input) = self
            .settings
            .as_mut()
            .and_then(|page| page.text.as_mut())
            .map(|draft| &mut draft.input)
        else {
            return;
        };
        match action {
            SettingsAction::Insert(text) => {
                input.insert(&text, crate::settings::TextDraft::LIMIT);
            }
            SettingsAction::DeleteChar => {
                input.backspace();
            }
            SettingsAction::DeleteForward => {
                input.delete_forward();
            }
            SettingsAction::DeleteWordBack => {
                input.delete_word_back();
            }
            SettingsAction::Cursor(movement) => input.move_cursor(movement),
            SettingsAction::Enter => self.commit_text_setting(),
            SettingsAction::Back => {
                if let Some(page) = self.settings.as_mut() {
                    page.text = None;
                }
            }
            _ => {}
        }
    }

    fn begin_text_setting(&mut self, id: crate::settings::SettingId) {
        use crate::settings::SettingId;
        if !self.ai.applies(id) {
            self.message = Some(match id {
                SettingId::AiAppName | SettingId::AiReferer => {
                    "Only used when the provider is OpenRouter".to_string()
                }
                SettingId::AiProviderName
                | SettingId::AiProviderKeyEnv
                | SettingId::AiProviderModels => {
                    "Only for a named provider. Add one first".to_string()
                }
                _ => "Only used when the provider is Ollama".to_string(),
            });
            return;
        }
        let value = match id {
            SettingId::AiServer => self.ai.endpoint(),
            SettingId::AiModel => self.ai.model.clone(),
            SettingId::AiApiKey => self.ai.api_key.clone(),
            SettingId::AiContextSize => {
                if self.ai.context_size.trim().is_empty() {
                    self.ai.global_context_size().to_string()
                } else {
                    self.ai.context_size.clone()
                }
            }
            SettingId::AiMaxTokens => self.ai.max_tokens.clone(),
            SettingId::AiModelContext | SettingId::AiModelMaxOutput => {
                if self.ai.model_key().is_none() {
                    self.message = Some("Set a model first".to_string());
                    return;
                }
                let limits = self.ai.model_limits();
                let own = if id == SettingId::AiModelContext {
                    limits.context
                } else {
                    limits.max_output
                };
                own.map(|n| n.to_string()).unwrap_or_default()
            }
            SettingId::AiTimeout => self.ai.resolved_timeout().to_string(),
            SettingId::AiRetries => self.ai.resolved_retries().to_string(),
            SettingId::AiAppName => self.ai.openrouter_app_name.clone(),
            SettingId::AiReferer => self.ai.openrouter_referer.clone(),
            SettingId::AiCompactKeep => self.ai.resolved_compact_keep().to_string(),
            SettingId::AiCompactBuffer => self.ai.resolved_compact_buffer().to_string(),
            SettingId::AiProviderAdd => String::new(),
            SettingId::LspAddServer
            | SettingId::LspCustomName
            | SettingId::LspCustomCommand
            | SettingId::LspCustomArgs
            | SettingId::LspCustomExtensions
            | SettingId::LspCustomLanguageId
            | SettingId::LspCustomRootMarkers => {
                if id == SettingId::LspAddServer
                    && self.appearance.lsp.custom.len() >= crate::settings::MAX_CUSTOM_SERVERS
                {
                    self.message = Some(format!(
                        "At most {} custom servers",
                        crate::settings::MAX_CUSTOM_SERVERS
                    ));
                    return;
                }
                let Some(value) = self.server_field_text(id) else {
                    return;
                };
                value
            }
            SettingId::AiProviderName
            | SettingId::AiProviderKeyEnv
            | SettingId::AiProviderModels => {
                let Some(index) = self.ai.active_named() else {
                    return;
                };
                let entry = &self.ai.named[index];
                match id {
                    SettingId::AiProviderName => entry.name.clone(),
                    SettingId::AiProviderKeyEnv => entry.api_key_env.clone(),
                    _ => entry.models.join(", "),
                }
            }
            _ => return,
        };
        if let Some(page) = self.settings.as_mut() {
            page.text = Some(crate::settings::TextDraft::new(value));
        }
        if id == SettingId::AiModel {
            let job = self.list_models_job();
            if let crate::jobs::Job::ListModels { url, .. } = &job {
                let fresh = self
                    .listed_models
                    .as_ref()
                    .is_some_and(|(have, _)| have == url);
                if !fresh && self.settings_models_pending.as_ref() != Some(url) {
                    self.listed_models_error = None;
                    self.settings_models_pending = Some(url.clone());
                    self.jobs.push(job);
                }
            }
        }
    }

    fn commit_text_setting(&mut self) {
        let Some(value) = self.settings.as_ref().and_then(|page| {
            page.text
                .as_ref()
                .map(|draft| draft.value().trim().to_string())
        }) else {
            return;
        };
        let id = self
            .settings
            .as_ref()
            .and_then(|page| page.section().items.get(page.row).map(|item| item.id));
        let changed = match id.map(|id| self.store_text_setting(id, value)) {
            Some(Ok(changed)) => changed,
            Some(Err(problem)) => {
                // Keep the draft open so the value can be fixed.
                self.message = Some(problem);
                return;
            }
            None => false,
        };
        if let Some(page) = self.settings.as_mut() {
            page.text = None;
        }
        let remembered = matches!(
            id,
            Some(crate::settings::SettingId::AiServer | crate::settings::SettingId::AiModel)
        ) && self.ai.remember_current();
        if changed || remembered {
            self.queue_settings_save();
        }
    }

    /// Validates and stores one typed value. `Ok(true)` when it changed.
    fn store_text_setting(
        &mut self,
        id: crate::settings::SettingId,
        value: String,
    ) -> Result<bool, String> {
        use crate::settings::{
            DEFAULT_RETRIES, DEFAULT_TIMEOUT_SECS, MAX_RETRIES, MAX_TOKENS_LIMIT,
            MODEL_CONTEXT_RANGE, SettingId, TIMEOUT_RANGE,
        };
        fn put<T: PartialEq>(slot: &mut T, next: T) -> bool {
            let changed = *slot != next;
            *slot = next;
            changed
        }
        if matches!(
            id,
            SettingId::LspAddServer
                | SettingId::LspCustomName
                | SettingId::LspCustomCommand
                | SettingId::LspCustomArgs
                | SettingId::LspCustomExtensions
                | SettingId::LspCustomLanguageId
                | SettingId::LspCustomRootMarkers
        ) {
            let changed = self.store_server_field(id, value)?;
            self.settle_settings_row();
            return Ok(changed);
        }
        Ok(match id {
            SettingId::AiServer => {
                let default = self.ai.provider.default_server();
                let stored = if value == default {
                    String::new()
                } else {
                    value
                };
                put(&mut self.ai.server, stored)
            }
            SettingId::AiModel => put(&mut self.ai.model, value),
            SettingId::AiApiKey => put(&mut self.ai.api_key, value),
            SettingId::AiContextSize => {
                let stored = if value.is_empty() {
                    "16384".to_string()
                } else {
                    value
                };
                put(&mut self.ai.context_size, stored)
            }
            SettingId::AiMaxTokens => {
                let lower = value.to_ascii_lowercase();
                let stored = if matches!(lower.as_str(), "off" | "none" | "0") {
                    "off".to_string()
                } else if value.is_empty() {
                    String::new()
                } else {
                    match value.parse::<u32>() {
                        Ok(n) if (1..=MAX_TOKENS_LIMIT).contains(&n) => n.to_string(),
                        _ => {
                            return Err(format!(
                                "Max tokens is blank, off, or 1 to {MAX_TOKENS_LIMIT}"
                            ));
                        }
                    }
                };
                put(&mut self.ai.max_tokens, stored)
            }
            SettingId::AiModelContext | SettingId::AiModelMaxOutput => {
                let context = id == SettingId::AiModelContext;
                let typed = value.replace(['_', ','], "");
                let lower = typed.to_ascii_lowercase();
                let number = if typed.is_empty() || matches!(lower.as_str(), "auto" | "default") {
                    None
                } else {
                    let range = if context {
                        MODEL_CONTEXT_RANGE
                    } else {
                        1..=MAX_TOKENS_LIMIT
                    };
                    match typed.parse::<u32>() {
                        Ok(n) if range.contains(&n) => Some(n),
                        _ => {
                            let name = if context {
                                "Model context"
                            } else {
                                "Model max output"
                            };
                            return Err(format!(
                                "{name} is blank or {} to {}",
                                range.start(),
                                range.end()
                            ));
                        }
                    }
                };
                let mut limits = self.ai.model_limits();
                if context {
                    limits.context = number;
                } else {
                    limits.max_output = number;
                }
                self.ai.set_model_limits(limits)
            }
            SettingId::AiTimeout => {
                let seconds = if value.is_empty() {
                    DEFAULT_TIMEOUT_SECS
                } else {
                    match value.trim_end_matches('s').trim().parse::<u32>() {
                        Ok(n) if TIMEOUT_RANGE.contains(&n) => n,
                        _ => {
                            return Err(format!(
                                "Request timeout is {} to {} seconds",
                                TIMEOUT_RANGE.start(),
                                TIMEOUT_RANGE.end()
                            ));
                        }
                    }
                };
                put(&mut self.ai.request_timeout, seconds)
            }
            SettingId::AiRetries => {
                let retries = if value.is_empty() {
                    DEFAULT_RETRIES
                } else {
                    match value.parse::<u32>() {
                        Ok(n) if n <= MAX_RETRIES => n,
                        _ => return Err(format!("Retries is 0 to {MAX_RETRIES}")),
                    }
                };
                put(&mut self.ai.retries, retries)
            }
            SettingId::AiAppName => put(&mut self.ai.openrouter_app_name, value),
            SettingId::AiReferer => put(&mut self.ai.openrouter_referer, value),
            SettingId::AiCompactKeep => {
                use crate::settings::{COMPACT_KEEP_RANGE, DEFAULT_COMPACT_KEEP};
                let keep = if value.is_empty() {
                    DEFAULT_COMPACT_KEEP
                } else {
                    match value.replace(['_', ','], "").parse::<u32>() {
                        Ok(n) if COMPACT_KEEP_RANGE.contains(&n) => n,
                        _ => {
                            return Err(format!(
                                "Keep tokens is {} to {}",
                                COMPACT_KEEP_RANGE.start(),
                                COMPACT_KEEP_RANGE.end()
                            ));
                        }
                    }
                };
                put(&mut self.ai.compact_keep, keep)
            }
            SettingId::AiCompactBuffer => {
                use crate::settings::{COMPACT_BUFFER_RANGE, DEFAULT_COMPACT_BUFFER};
                let buffer = if value.is_empty() {
                    DEFAULT_COMPACT_BUFFER
                } else {
                    match value.trim_end_matches('%').trim().parse::<u32>() {
                        Ok(n) if COMPACT_BUFFER_RANGE.contains(&n) => n,
                        _ => {
                            return Err(format!(
                                "Compact buffer is {} to {} percent",
                                COMPACT_BUFFER_RANGE.start(),
                                COMPACT_BUFFER_RANGE.end()
                            ));
                        }
                    }
                };
                put(&mut self.ai.compact_buffer, buffer)
            }
            SettingId::AiProviderAdd => {
                self.ai.add_named(&value)?;
                self.message = Some(format!(
                    "Added {value}; set its Server, Model, and API key below"
                ));
                true
            }
            SettingId::AiProviderName => self.ai.rename_named(&value)?,
            SettingId::AiProviderKeyEnv => {
                if !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err("API key variable is letters, digits, and _".to_string());
                }
                match self.ai.active_named() {
                    Some(index) => put(&mut self.ai.named[index].api_key_env, value),
                    None => false,
                }
            }
            SettingId::AiProviderModels => {
                let mut models: Vec<String> = Vec::new();
                for model in value.split(',').map(str::trim).filter(|m| !m.is_empty()) {
                    if !models.iter().any(|have| have == model) {
                        models.push(model.to_string());
                    }
                }
                models.truncate(20);
                match self.ai.active_named() {
                    Some(index) => put(&mut self.ai.named[index].models, models),
                    None => false,
                }
            }
            _ => false,
        })
    }

    fn preview_choice(&mut self, id: crate::settings::SettingId, index: usize) {
        use crate::settings::SettingId;
        match id {
            SettingId::ColorTheme => {
                self.appearance.select_color_index(index);
            }
            SettingId::SyntaxTheme => {
                self.appearance.select_syntax_index(index);
            }
            SettingId::TabWidth
            | SettingId::IndentWithSpaces
            | SettingId::LineEnding
            | SettingId::AutoIndent
            | SettingId::Mouse
            | SettingId::DoubleEscCommandBar
            | SettingId::Modeless
            | SettingId::ModeHints
            | SettingId::StartMode
            | SettingId::KeyStyle
            | SettingId::MatchBrackets
            | SettingId::ColorizeBrackets
            | SettingId::EdgeMargin
            | SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => {
                self.editor_prefs.set_choice(id, index);
                self.apply_editor_prefs();
            }
            SettingId::TrimTrailingSpace | SettingId::FinalNewline | SettingId::ShowHidden => {
                self.file_prefs.set_choice(id, index);
            }
            id @ (SettingId::LanguageServer
            | SettingId::CheckOnSave
            | SettingId::FormatOnSave
            | SettingId::PythonChecking) => {
                self.appearance.lsp.set_choice(id, index);
            }
            id @ (SettingId::AiEnabled
            | SettingId::AiAutoApprove
            | SettingId::AiStreaming
            | SettingId::AiProvider
            | SettingId::AiThink
            | SettingId::AiAutoCompact
            | SettingId::AiModelTools
            | SettingId::AiProviderKind) => {
                self.ai.set_choice(id, index);
            }
            SettingId::AiServer
            | SettingId::AiModel
            | SettingId::AiApiKey
            | SettingId::AiContextSize
            | SettingId::AiMaxTokens
            | SettingId::AiModelContext
            | SettingId::AiModelMaxOutput
            | SettingId::AiTimeout
            | SettingId::AiRetries
            | SettingId::AiAppName
            | SettingId::AiReferer
            | SettingId::AiProviderAdd
            | SettingId::AiProviderName
            | SettingId::AiProviderKeyEnv
            | SettingId::AiProviderModels
            | SettingId::AiProviderDelete
            | SettingId::AiClearRecent
            | SettingId::AiCompactKeep
            | SettingId::AiCompactBuffer
            | SettingId::AiDetected
            | SettingId::LspServer(_)
            | SettingId::LspAddServer
            | SettingId::LspCustomName
            | SettingId::LspCustomCommand
            | SettingId::LspCustomArgs
            | SettingId::LspCustomExtensions
            | SettingId::LspCustomLanguageId
            | SettingId::LspCustomRootMarkers
            | SettingId::Binding(_) => return,
        }
        if let Some(menu) = self.settings.as_mut().and_then(|page| page.menu.as_mut()) {
            menu.index = index;
        }
    }

    fn restore_choice(&mut self, id: crate::settings::SettingId, origin: &str) {
        use crate::settings::SettingId;
        match id {
            SettingId::ColorTheme => {
                self.appearance.select_color_id(origin);
            }
            SettingId::SyntaxTheme => {
                self.appearance.select_syntax_id(origin);
            }
            SettingId::TabWidth
            | SettingId::IndentWithSpaces
            | SettingId::LineEnding
            | SettingId::AutoIndent
            | SettingId::Mouse
            | SettingId::DoubleEscCommandBar
            | SettingId::Modeless
            | SettingId::ModeHints
            | SettingId::StartMode
            | SettingId::KeyStyle
            | SettingId::MatchBrackets
            | SettingId::ColorizeBrackets
            | SettingId::EdgeMargin
            | SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => {
                self.editor_prefs.restore_choice(id, origin);
                self.apply_editor_prefs();
            }
            SettingId::TrimTrailingSpace | SettingId::FinalNewline | SettingId::ShowHidden => {
                self.file_prefs.restore_choice(id, origin);
            }
            id @ (SettingId::LanguageServer
            | SettingId::CheckOnSave
            | SettingId::FormatOnSave
            | SettingId::PythonChecking) => {
                self.appearance.lsp.restore_choice(id, origin);
            }
            id @ (SettingId::AiEnabled
            | SettingId::AiAutoApprove
            | SettingId::AiStreaming
            | SettingId::AiProvider
            | SettingId::AiThink
            | SettingId::AiAutoCompact
            | SettingId::AiModelTools
            | SettingId::AiProviderKind) => {
                self.ai.restore_choice(id, origin);
            }
            SettingId::AiServer
            | SettingId::AiModel
            | SettingId::AiApiKey
            | SettingId::AiContextSize
            | SettingId::AiMaxTokens
            | SettingId::AiModelContext
            | SettingId::AiModelMaxOutput
            | SettingId::AiTimeout
            | SettingId::AiRetries
            | SettingId::AiAppName
            | SettingId::AiReferer
            | SettingId::AiProviderAdd
            | SettingId::AiProviderName
            | SettingId::AiProviderKeyEnv
            | SettingId::AiProviderModels
            | SettingId::AiProviderDelete
            | SettingId::AiClearRecent
            | SettingId::AiCompactKeep
            | SettingId::AiCompactBuffer
            | SettingId::AiDetected
            | SettingId::LspServer(_)
            | SettingId::LspAddServer
            | SettingId::LspCustomName
            | SettingId::LspCustomCommand
            | SettingId::LspCustomArgs
            | SettingId::LspCustomExtensions
            | SettingId::LspCustomLanguageId
            | SettingId::LspCustomRootMarkers
            | SettingId::Binding(_) => {}
        }
    }

    fn current_choice_id(&self, id: crate::settings::SettingId) -> String {
        use crate::settings::SettingId;
        match id {
            SettingId::ColorTheme => self.appearance.color.id.clone(),
            SettingId::SyntaxTheme => self.appearance.syntax.id.clone(),
            SettingId::TabWidth
            | SettingId::IndentWithSpaces
            | SettingId::LineEnding
            | SettingId::AutoIndent
            | SettingId::Mouse
            | SettingId::DoubleEscCommandBar
            | SettingId::Modeless
            | SettingId::ModeHints
            | SettingId::StartMode
            | SettingId::KeyStyle
            | SettingId::MatchBrackets
            | SettingId::ColorizeBrackets
            | SettingId::EdgeMargin
            | SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => self.editor_prefs.choice_token(id),
            SettingId::TrimTrailingSpace | SettingId::FinalNewline | SettingId::ShowHidden => {
                self.file_prefs.choice_token(id)
            }
            id @ (SettingId::LanguageServer
            | SettingId::CheckOnSave
            | SettingId::FormatOnSave
            | SettingId::PythonChecking) => self.appearance.lsp.choice_token(id),
            id @ (SettingId::AiEnabled
            | SettingId::AiAutoApprove
            | SettingId::AiStreaming
            | SettingId::AiProvider
            | SettingId::AiThink
            | SettingId::AiAutoCompact
            | SettingId::AiModelTools
            | SettingId::AiProviderKind) => self.ai.choice_token(id),
            SettingId::AiServer
            | SettingId::AiModel
            | SettingId::AiApiKey
            | SettingId::AiContextSize
            | SettingId::AiMaxTokens
            | SettingId::AiModelContext
            | SettingId::AiModelMaxOutput
            | SettingId::AiTimeout
            | SettingId::AiRetries
            | SettingId::AiAppName
            | SettingId::AiReferer
            | SettingId::AiProviderAdd
            | SettingId::AiProviderName
            | SettingId::AiProviderKeyEnv
            | SettingId::AiProviderModels
            | SettingId::AiProviderDelete
            | SettingId::AiClearRecent
            | SettingId::AiCompactKeep
            | SettingId::AiCompactBuffer
            | SettingId::AiDetected
            | SettingId::LspServer(_)
            | SettingId::LspAddServer
            | SettingId::LspCustomName
            | SettingId::LspCustomCommand
            | SettingId::LspCustomArgs
            | SettingId::LspCustomExtensions
            | SettingId::LspCustomLanguageId
            | SettingId::LspCustomRootMarkers
            | SettingId::Binding(_) => String::new(),
        }
    }

    fn choice_state(&self, id: crate::settings::SettingId) -> Option<(usize, String, usize)> {
        use crate::settings::{EditorPrefs, FilePrefs, LspPrefs, SettingId};
        let (index, token, len) = match id {
            SettingId::ColorTheme => (
                self.appearance.color_index(),
                self.appearance.color.id.clone(),
                self.appearance.color_count(),
            ),
            SettingId::SyntaxTheme => (
                self.appearance.syntax_index(),
                self.appearance.syntax.id.clone(),
                self.appearance.syntax_count(),
            ),
            SettingId::TabWidth
            | SettingId::IndentWithSpaces
            | SettingId::LineEnding
            | SettingId::AutoIndent
            | SettingId::Mouse
            | SettingId::DoubleEscCommandBar
            | SettingId::Modeless
            | SettingId::ModeHints
            | SettingId::StartMode
            | SettingId::KeyStyle
            | SettingId::MatchBrackets
            | SettingId::ColorizeBrackets
            | SettingId::EdgeMargin
            | SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => (
                self.editor_prefs.choice_index(id),
                self.editor_prefs.choice_token(id),
                EditorPrefs::choice_names(id).len(),
            ),
            SettingId::TrimTrailingSpace | SettingId::FinalNewline | SettingId::ShowHidden => (
                self.file_prefs.choice_index(id),
                self.file_prefs.choice_token(id),
                FilePrefs::choice_names(id).len(),
            ),
            id @ (SettingId::LanguageServer
            | SettingId::CheckOnSave
            | SettingId::FormatOnSave
            | SettingId::PythonChecking) => (
                self.appearance.lsp.choice_index(id),
                self.appearance.lsp.choice_token(id),
                LspPrefs::choice_names(id).len(),
            ),
            id @ (SettingId::AiEnabled
            | SettingId::AiAutoApprove
            | SettingId::AiStreaming
            | SettingId::AiProvider
            | SettingId::AiThink
            | SettingId::AiAutoCompact
            | SettingId::AiModelTools
            | SettingId::AiProviderKind) => (
                self.ai.choice_index(id),
                self.ai.choice_token(id),
                self.ai.choice_names_with(id).len(),
            ),
            SettingId::AiServer
            | SettingId::AiModel
            | SettingId::AiApiKey
            | SettingId::AiContextSize
            | SettingId::AiMaxTokens
            | SettingId::AiModelContext
            | SettingId::AiModelMaxOutput
            | SettingId::AiTimeout
            | SettingId::AiRetries
            | SettingId::AiAppName
            | SettingId::AiReferer
            | SettingId::AiProviderAdd
            | SettingId::AiProviderName
            | SettingId::AiProviderKeyEnv
            | SettingId::AiProviderModels
            | SettingId::AiProviderDelete
            | SettingId::AiClearRecent
            | SettingId::AiCompactKeep
            | SettingId::AiCompactBuffer
            | SettingId::AiDetected
            | SettingId::LspServer(_)
            | SettingId::LspAddServer
            | SettingId::LspCustomName
            | SettingId::LspCustomCommand
            | SettingId::LspCustomArgs
            | SettingId::LspCustomExtensions
            | SettingId::LspCustomLanguageId
            | SettingId::LspCustomRootMarkers
            | SettingId::Binding(_) => return None,
        };
        Some((index, token, len))
    }

    fn apply_editor_prefs(&mut self) {
        let spaces = self.editor_prefs.indent_with_spaces;
        let width = usize::from(self.editor_prefs.tab_width);
        let forced = self.editor_prefs.line_ending.forced();
        for editor in &mut self.editors {
            for tab in &mut editor.tabs {
                tab.buffer.apply_editor_style(spaces, width, forced);
            }
        }
        self.sync_modal();
    }

    fn style_buffer(&self, mut buffer: crate::buffer::Buffer) -> crate::buffer::Buffer {
        buffer.apply_editor_style(
            self.editor_prefs.indent_with_spaces,
            usize::from(self.editor_prefs.tab_width),
            self.editor_prefs.line_ending.forced(),
        );
        buffer
    }

    fn reset_highlighted(&mut self) {
        let Some(page) = self.settings.clone() else {
            return;
        };
        if let Some(page) = self.settings.as_mut() {
            page.capture = false;
            page.menu = None;
            page.text = None;
        }
        if page.inside
            && let Some(crate::settings::SettingId::LspServer(row)) =
                page.section().items.get(page.row).map(|item| item.id)
        {
            self.reset_server_row(row);
            return;
        }
        if page.inside {
            if let Some(item) = page.section().items.get(page.row) {
                self.reset_one(item.id);
                self.message = Some(format!("Restored {}", item.label));
            }
        } else {
            let name = page.section().name;
            let ids: Vec<_> = page.section().items.iter().map(|item| item.id).collect();
            for id in ids {
                self.reset_one(id);
            }
            self.message = Some(format!("Restored {name}"));
        }
        self.keys = crate::keys::KeyMap::resolve(&self.key_overrides);
        self.apply_editor_prefs();
        self.queue_settings_save();
        self.lsp_prefs_dirty = true;
    }

    fn reset_one(&mut self, id: crate::settings::SettingId) {
        use crate::settings::{PythonCheck, SettingId};
        match id {
            SettingId::TabWidth
            | SettingId::IndentWithSpaces
            | SettingId::LineEnding
            | SettingId::AutoIndent
            | SettingId::Mouse
            | SettingId::DoubleEscCommandBar
            | SettingId::Modeless
            | SettingId::ModeHints
            | SettingId::StartMode
            | SettingId::KeyStyle
            | SettingId::MatchBrackets
            | SettingId::ColorizeBrackets
            | SettingId::EdgeMargin
            | SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => {
                self.editor_prefs.reset(id);
            }
            SettingId::TrimTrailingSpace | SettingId::FinalNewline | SettingId::ShowHidden => {
                self.file_prefs.reset(id)
            }
            SettingId::ColorTheme => {
                self.appearance.select_color_id("tokyo-night");
            }
            SettingId::SyntaxTheme => {
                self.appearance.select_syntax_id("tokyo-night");
            }
            SettingId::Binding(id) => {
                self.key_overrides.remove(id);
            }
            SettingId::LanguageServer => self.appearance.lsp.enabled = true,
            SettingId::CheckOnSave => self.appearance.lsp.check_on_save = true,
            SettingId::FormatOnSave => self.appearance.lsp.format_on_save = false,
            SettingId::PythonChecking => self.appearance.lsp.python = PythonCheck::Basic,
            id @ (SettingId::AiEnabled
            | SettingId::AiAutoApprove
            | SettingId::AiStreaming
            | SettingId::AiProvider
            | SettingId::AiServer
            | SettingId::AiModel
            | SettingId::AiApiKey
            | SettingId::AiContextSize
            | SettingId::AiThink
            | SettingId::AiProviderKind
            | SettingId::AiMaxTokens
            | SettingId::AiModelContext
            | SettingId::AiModelMaxOutput
            | SettingId::AiTimeout
            | SettingId::AiRetries
            | SettingId::AiAppName
            | SettingId::AiReferer
            | SettingId::AiClearRecent
            | SettingId::AiCompactKeep
            | SettingId::AiCompactBuffer
            | SettingId::AiAutoCompact
            | SettingId::AiModelTools
            | SettingId::AiProviderAdd
            | SettingId::AiProviderName
            | SettingId::AiProviderKeyEnv
            | SettingId::AiProviderModels
            | SettingId::AiProviderDelete) => self.ai.reset(id),
            SettingId::AiDetected => self.forget_detected(),
            // Restoring the whole section turns built-ins back on; custom
            // servers are kept and turned on. Deleting one is `Delete` on its row.
            SettingId::LspServer(row) => {
                if let Some(name) = self.appearance.lsp.server_row_name(row) {
                    self.appearance.lsp.set_server_enabled(&name, true);
                }
            }
            SettingId::LspAddServer
            | SettingId::LspCustomName
            | SettingId::LspCustomCommand
            | SettingId::LspCustomArgs
            | SettingId::LspCustomExtensions
            | SettingId::LspCustomLanguageId
            | SettingId::LspCustomRootMarkers => {}
        }
    }

    fn assign_highlighted(&mut self, token: &str) {
        let Some(id) = self.settings.as_ref().and_then(|page| {
            page.section()
                .items
                .get(page.row)
                .and_then(|item| match item.id {
                    crate::settings::SettingId::Binding(id) => Some(id),
                    _ => None,
                })
        }) else {
            return;
        };
        let label = crate::keys::KeyMap::label(id);
        match crate::settings::assign_binding(&mut self.key_overrides, id, token) {
            Ok(shown) => {
                if let Some(page) = self.settings.as_mut() {
                    page.capture = false;
                }
                self.keys = crate::keys::KeyMap::resolve(&self.key_overrides);
                self.queue_settings_save();
                self.message = Some(format!("{label} is {shown}"));
            }
            Err(message) => self.message = Some(message),
        }
    }

    fn handle_command_bar(&mut self, action: CommandBarAction) {
        if matches!(action, CommandBarAction::ToChat) {
            self.command_bar = None;
            self.cancel_resume();
            self.focus_agent();
            return;
        }
        let ghost = if matches!(action, CommandBarAction::AcceptHint) {
            self.argument_ghost()
        } else {
            None
        };
        let Some(context) = self.command_bar.as_ref().map(|bar| bar.context) else {
            return;
        };
        let files = self.command_bar.as_ref().is_some_and(|bar| bar.files);
        let recent = self.recent_for(context);
        let folders = self.workspace_choices();
        let listing = folders.is_some();
        let Some(bar) = self.command_bar.as_mut() else {
            return;
        };
        let count = folders
            .as_ref()
            .map(|rows| rows.len())
            .unwrap_or_else(|| suggestions(&bar.input, recent, context, files).len());
        match action {
            CommandBarAction::Insert(text) => {
                if bar.insert(&text) {
                    bar.selected = 0;
                    bar.prompted = None;
                }
            }
            CommandBarAction::Backspace
            | CommandBarAction::DeleteForward
            | CommandBarAction::DeleteWordBack => {
                let changed = match action {
                    CommandBarAction::Backspace => bar.backspace(),
                    CommandBarAction::DeleteForward => bar.delete_forward(),
                    _ => bar.delete_word_back(),
                };
                if changed {
                    bar.selected = 0;
                    bar.prompted = None;
                }
            }
            CommandBarAction::Cursor(movement) => bar.move_cursor(movement),
            CommandBarAction::SelectNext if count > 0 => bar.selected = (bar.selected + 1) % count,
            CommandBarAction::SelectPrev if count > 0 => {
                bar.selected = (bar.selected + count - 1) % count;
            }
            CommandBarAction::SelectNext | CommandBarAction::SelectPrev => {}
            CommandBarAction::Complete
                if listing
                    || (context == CommandContext::Editor && is_line_number(bar.query())) => {}
            CommandBarAction::Complete => {
                if let Some(spec) = bar.selected(recent) {
                    bar.set_input(completed_input(spec));
                    bar.selected = 0;
                    bar.prompted = None;
                }
            }
            CommandBarAction::AcceptHint if !bar.at_end() => {
                bar.move_cursor(crate::command::LineMove::Right);
            }
            CommandBarAction::AcceptHint => {
                if let Some(ghost) = ghost {
                    bar.input.push_str(&ghost);
                    bar.cursor = None;
                    bar.selected = 0;
                    bar.prompted = None;
                }
            }
            CommandBarAction::Submit => self.submit_command(),
            CommandBarAction::Close => {
                self.command_bar = None;
                self.cancel_resume();
            }
            CommandBarAction::ToChat => {}
        }
    }

    /// Dim remainder of a file or folder name, drawn after the typed argument.
    /// Names come from the explorer's scanned tree, so nothing is read from disk here.
    pub fn argument_ghost(&self) -> Option<String> {
        let bar = self.command_bar.as_ref()?;
        if !bar.at_end() {
            return None;
        }
        let spec = find_command(&bar.query().to_lowercase(), bar.context, bar.files)?;
        let source = name_source(spec.id)?;
        let typed = bar.argument()?;
        ghost_suffix(typed, &self.name_candidates(source))
    }

    /// Saved folders while `workspace` is waiting for a path. `None` for every other command.
    pub fn workspace_choices(&self) -> Option<Vec<String>> {
        let bar = self.command_bar.as_ref()?;
        let spec = find_command(&bar.query().to_lowercase(), bar.context, bar.files)?;
        if spec.id != CommandId::Workspace || bar.argument_slot().is_none() {
            return None;
        }
        let typed = bar.argument().unwrap_or("");
        Some(
            self.name_candidates(NameSource::Workspace)
                .into_iter()
                .filter(|path| typed.is_empty() || name_prefix(typed, path))
                .collect(),
        )
    }

    fn name_candidates(&self, source: NameSource) -> Vec<String> {
        let entries = self.explorer.entries();
        match source {
            NameSource::Directory => entries
                .iter()
                .filter(|entry| entry.is_dir)
                .map(|entry| display_rel(&entry.path))
                .collect(),
            NameSource::Path => entries
                .iter()
                .map(|entry| display_rel(&entry.path))
                .collect(),
            NameSource::PreviewSide => crate::action::Side::ALL
                .iter()
                .map(|side| side.token().to_string())
                .collect(),
            NameSource::Workspace => self
                .sessions
                .iter()
                .filter(|session| {
                    !crate::session::same_directory(&session.root, &self.explorer.root)
                })
                .map(|session| session.root.display().to_string())
                .collect(),
            NameSource::NewEntry => {
                let bar = self.command_bar.as_ref();
                let typed = bar.and_then(CommandBar::argument).unwrap_or("");
                let rooted = typed.starts_with(['/', '\\']);
                let in_explorer = bar.is_some_and(|bar| bar.context == CommandContext::Explorer);
                let base = if rooted || !in_explorer {
                    PathBuf::new()
                } else {
                    self.new_entry_base()
                };
                entries
                    .iter()
                    .filter(|entry| entry.is_dir)
                    .filter_map(|entry| entry.path.strip_prefix(&base).ok())
                    .filter(|rel| !rel.as_os_str().is_empty())
                    .map(|rel| {
                        if rooted {
                            format!("/{}", display_rel(rel))
                        } else {
                            display_rel(rel)
                        }
                    })
                    .collect()
            }
            NameSource::Sibling => {
                let Some(selected) = self
                    .rename_source()
                    .ok()
                    .and_then(|path| relative_to(&self.explorer.root, &path))
                else {
                    return Vec::new();
                };
                let parent = selected.parent().unwrap_or(Path::new(""));
                entries
                    .iter()
                    .filter(|entry| entry.path.parent().unwrap_or(Path::new("")) == parent)
                    .map(|entry| entry.name.clone())
                    .collect()
            }
        }
    }

    fn focus_editor(&mut self) {
        if self.explorer.focused {
            self.explorer.blur();
            self.end_file_mode();
        }
    }

    fn find_query(&self) -> Result<String, String> {
        self.active_editor()
            .tab()
            .find_query
            .clone()
            .filter(|query| !query.is_empty())
            .ok_or_else(|| "Nothing to find".to_string())
    }

    /// True while explorer FIND results are on screen. The badge reads `FILTER`.
    pub fn filtering(&self) -> bool {
        self.file_find.is_some()
    }

    /// How printable keys behave in the explorer for the current Modeless / Key style.
    pub fn explorer_keys(&self) -> crate::input::ExplorerKeys {
        use crate::input::ExplorerKeys;
        use crate::modal::KeyStyle;
        if self.filtering()
            || self.editor_prefs.modeless
            || self.editor_prefs.key_style != KeyStyle::Vim
        {
            return ExplorerKeys::Immediate;
        }
        if self.explorer.filter_editing || !self.explorer.filter.is_empty() {
            ExplorerKeys::VimFilter
        } else {
            ExplorerKeys::VimNav
        }
    }

    /// The filter box cursor is shown when typed characters go into the name filter.
    pub fn explorer_filter_cursor(&self) -> bool {
        self.explorer.focused
            && self.explorer.file_query.is_none()
            && self.explorer_keys() != crate::input::ExplorerKeys::VimNav
    }

    /// True while REPLACE is aimed at the files in FILTER mode.
    pub fn replacing_files(&self) -> bool {
        self.replace_mode
            .as_ref()
            .is_some_and(|mode| mode.searches_files())
    }

    /// True while the FIND badge is collecting a file search.
    pub fn finding_files(&self) -> bool {
        self.find_mode
            .as_ref()
            .is_some_and(|mode| mode.searches_files())
    }

    fn open_find_mode(&mut self, query: &str) {
        if self.explorer.open && self.explorer.focused {
            self.open_file_find(query);
            if !query.is_empty() {
                self.submit_file_find();
            }
            return;
        }
        let query = if query.is_empty() {
            self.active_editor()
                .tab()
                .find_query
                .clone()
                .unwrap_or_default()
        } else {
            query.to_string()
        };
        self.focus_editor();
        self.command_bar = None;
        self.replace_mode = None;
        self.find_mode = Some(FindMode {
            query: query.clone(),
            scope: FindScope::Buffer,
        });
        self.live_query(&query);
    }

    fn open_file_find(&mut self, query: &str) {
        let query = if query.is_empty() {
            self.file_find_query.clone()
        } else {
            query.to_string()
        };
        if !query.is_empty() {
            self.file_find_query = query.clone();
        }
        self.command_bar = None;
        self.replace_mode = None;
        self.find_mode = Some(FindMode {
            query,
            scope: FindScope::Files,
        });
    }

    fn handle_find(&mut self, action: FindAction) {
        match action {
            FindAction::Close => {
                let files = self.finding_files();
                self.find_mode = None;
                if files {
                    self.exit_file_find();
                }
            }
            FindAction::Submit => {
                if self.finding_files() {
                    self.submit_file_find();
                } else {
                    self.find_mode = None;
                }
            }
            FindAction::Files => self.show_file_find(),
            FindAction::Insert(text) => {
                let Some((query, files)) = self.push_find_text(&text) else {
                    return;
                };
                if files {
                    if !query.is_empty() {
                        self.file_find_query = query;
                    }
                } else {
                    self.live_query(&query);
                }
            }
            FindAction::Backspace => {
                let Some((query, files)) = self.pop_find_text() else {
                    return;
                };
                if !files {
                    self.live_query(&query);
                }
            }
            FindAction::Next => {
                if self.finding_files() {
                    return;
                }
                if let Err(message) = self.find_adjacent(true) {
                    self.message = Some(message);
                }
            }
            FindAction::Prev => {
                if self.finding_files() {
                    return;
                }
                if let Err(message) = self.find_adjacent(false) {
                    self.message = Some(message);
                }
            }
        }
    }

    fn push_find_text(&mut self, text: &str) -> Option<(String, bool)> {
        let mode = self.find_mode.as_mut()?;
        mode.query.push_str(text);
        Some((mode.query.clone(), mode.searches_files()))
    }

    fn pop_find_text(&mut self) -> Option<(String, bool)> {
        let mode = self.find_mode.as_mut()?;
        mode.query.pop();
        Some((mode.query.clone(), mode.searches_files()))
    }

    fn submit_file_find(&mut self) {
        let Some(query) = self.find_mode.as_ref().map(|mode| mode.query.clone()) else {
            return;
        };
        if query.is_empty() {
            self.message = Some("Nothing to find".to_string());
            return;
        }
        self.file_find_query = query.clone();
        self.file_find_generation = self.file_find_generation.wrapping_add(1);
        let generation = self.file_find_generation;
        let texts = self.open_file_ropes();
        let files = self
            .explorer
            .entries()
            .iter()
            .filter(|entry| !entry.is_dir)
            .map(|entry| (entry.path.clone(), texts.get(&entry.path).cloned()))
            .collect();
        self.file_find = Some(FileFind {
            query: query.clone(),
            generation,
        });
        self.explorer.clear_file_search();
        self.explorer.file_query = Some(query.clone());
        self.find_mode = None;
        self.explorer.open = true;
        self.explorer.focused = true;
        self.jobs.push(Job::FindFiles {
            root: self.explorer.root.clone(),
            query,
            generation,
            files,
        });
        self.message = Some("Searching…".to_string());
    }

    fn show_file_find(&mut self) {
        if self.file_find.is_none() {
            return;
        }
        self.find_mode = None;
        self.replace_mode = None;
        self.command_bar = None;
        self.explorer.open = true;
        self.explorer.focused = true;
    }

    fn exit_file_find(&mut self) {
        self.file_find = None;
        self.reveal_find = None;
        self.find_mode = None;
        self.replace_notice = None;
        self.explorer.clear_marks();
        self.explorer.clear_file_search();
    }

    fn finish_file_find(&mut self, generation: u64, hits: Vec<(PathBuf, usize)>) {
        let Some(search) = &self.file_find else {
            return;
        };
        if search.generation != generation {
            return;
        }
        let matches: usize = hits.iter().map(|(_, count)| *count).sum();
        let files = hits.len();
        self.explorer.show_file_hits(hits.into_iter().collect());
        if let Some(notice) = self.replace_notice.take() {
            self.message = Some(notice);
            return;
        }
        self.message = Some(if files == 0 {
            "Not found".to_string()
        } else {
            let match_word = if matches == 1 { "match" } else { "matches" };
            let file_word = if files == 1 { "file" } else { "files" };
            format!("{matches} {match_word} in {files} {file_word}")
        });
    }

    fn refresh_file_find(&mut self) {
        let Some(query) = self.file_find.as_ref().map(|search| search.query.clone()) else {
            return;
        };
        self.file_find_generation = self.file_find_generation.wrapping_add(1);
        let generation = self.file_find_generation;
        let texts = self.open_file_ropes();
        let files = self
            .explorer
            .entries()
            .iter()
            .filter(|entry| !entry.is_dir)
            .map(|entry| (entry.path.clone(), texts.get(&entry.path).cloned()))
            .collect();
        if let Some(search) = self.file_find.as_mut() {
            search.generation = generation;
        }
        self.explorer.file_query = Some(query.clone());
        self.jobs.push(Job::FindFiles {
            root: self.explorer.root.clone(),
            query,
            generation,
            files,
        });
    }

    /// Open buffers keyed by path relative to the explorer root.
    /// Rope clones are cheap; the FindFiles worker stringifies or scans chunks.
    /// Includes every open file so project search matches the buffer (dirty or not).
    fn open_file_ropes(&self) -> HashMap<PathBuf, Rope> {
        let mut texts = HashMap::new();
        for editor in &self.editors {
            for tab in editor.tabs() {
                let Some(path) = &tab.path else {
                    continue;
                };
                let Some(rel) = self.relative_to_root(path) else {
                    continue;
                };
                texts.insert(rel, tab.buffer.rope().clone());
            }
        }
        texts
    }

    /// The same folder, including when one path is `E:\Work\app` and the other differs by case or a `\\?\` prefix that `absolute` folds.
    fn same_root(&self, root: &Path) -> bool {
        root == self.explorer.root || crate::session::same_directory(root, &self.explorer.root)
    }

    fn relative_to_root(&self, path: &Path) -> Option<PathBuf> {
        relative_to(&self.explorer.root, path)
    }

    /// Selects the first match of `query`. An empty query leaves the cursor where it is.
    fn live_query(&mut self, query: &str) {
        if query.is_empty() {
            self.message = None;
            return;
        }
        self.active_editor_mut().tab_mut().find_query = Some(query.to_string());
        if let Err(message) = self.seek_match(MatchSeek::First) {
            self.message = Some(message);
        }
    }

    fn find_adjacent(&mut self, forward: bool) -> Result<(), String> {
        self.focus_editor();
        if let Some(query) = self.find_mode.as_ref().map(|mode| mode.query.clone()) {
            if query.is_empty() {
                return Err("Nothing to find".to_string());
            }
            self.active_editor_mut().tab_mut().find_query = Some(query);
        }
        self.seek_match(if forward {
            MatchSeek::Next
        } else {
            MatchSeek::Prev
        })
    }

    fn seek_match(&mut self, seek: MatchSeek) -> Result<(), String> {
        let query = self.find_query()?;
        let spans = self.buffer().find_spans(&query);
        if spans.is_empty() {
            return Err("Not found".to_string());
        }
        let index = match seek {
            MatchSeek::First => 0,
            MatchSeek::Next => {
                let origin = self.match_origin(&query, true);
                spans
                    .iter()
                    .position(|(start, _)| *start >= origin)
                    .unwrap_or(0)
            }
            MatchSeek::Prev => {
                let origin = self.match_origin(&query, false);
                spans
                    .iter()
                    .rposition(|(start, _)| *start < origin)
                    .unwrap_or(spans.len() - 1)
            }
        };
        let (start, end) = spans[index];
        self.buffer_mut().select_span(start, end);
        self.message = Some(format!("{} of {}", index + 1, spans.len()));
        Ok(())
    }

    /// End of the selected match when moving forward, start when moving backward.
    /// A caret that is not on the search text uses the cursor itself.
    fn match_origin(&self, query: &str, forward: bool) -> usize {
        let buffer = self.buffer();
        let sel = buffer.selection();
        if !sel.is_empty() && buffer.selected_text() == query {
            if forward { sel.to() } else { sel.from() }
        } else {
            sel.head
        }
    }

    fn replace_query(&mut self, replacement: &str, all: bool) -> Result<(), String> {
        self.focus_editor();
        let query = self.find_query()?;
        if all {
            let count = self.buffer().find_spans(&query).len();
            if count == 0 {
                return Err("Not found".to_string());
            }
            let replacement = replacement.to_string();
            self.edit(|buffer| {
                buffer.replace_all(&query, &replacement);
            });
            self.message = Some(format!("Replaced {count}"));
            return Ok(());
        }

        let spans = self.buffer().find_spans(&query);
        if spans.is_empty() {
            return Err("Not found".to_string());
        }
        let index = self.replace_index(&query, &spans);
        let (start, end) = spans[index];
        let replacement = replacement.to_string();
        self.edit(|buffer| buffer.replace_span(start, end, &replacement));
        let cursor = start + replacement.chars().count();
        let spans = self.buffer().find_spans(&query);
        if spans.is_empty() {
            self.message = Some("Replaced 1".to_string());
            return Ok(());
        }
        let (index, (start, end)) = spans
            .iter()
            .enumerate()
            .find(|(_, (start, _))| *start >= cursor)
            .map(|(index, span)| (index, *span))
            .unwrap_or((0, spans[0]));
        self.buffer_mut().select_span(start, end);
        self.message = Some(format!("Replaced 1, {} of {}", index + 1, spans.len()));
        Ok(())
    }

    /// The selected match when it is the search text, otherwise the match that
    /// contains the cursor, otherwise the next match at or after the cursor.
    fn replace_index(&self, query: &str, spans: &[(usize, usize)]) -> usize {
        let buffer = self.buffer();
        let sel = buffer.selection();
        if !sel.is_empty()
            && buffer.selected_text() == query
            && let Some(index) = spans
                .iter()
                .position(|(start, end)| *start == sel.from() && *end == sel.to())
        {
            return index;
        }
        let head = sel.head;
        if let Some(index) = spans
            .iter()
            .position(|(start, end)| *start <= head && head < *end)
        {
            return index;
        }
        spans
            .iter()
            .position(|(start, _)| *start >= head)
            .unwrap_or(0)
    }

    /// How many columns of the selected text are shown before `...`.
    const REPLACE_PREVIEW: usize = 24;

    fn open_replace_mode(&mut self, replacement: &str) {
        if self.explorer.open && self.explorer.focused {
            if self.filtering() {
                self.open_file_replace(replacement);
            } else {
                self.message = Some("replace applies in FILTER mode".to_string());
            }
            return;
        }
        let replacement = if replacement.is_empty() {
            self.active_editor().tab().replace_text.clone()
        } else {
            replacement.to_string()
        };
        self.focus_editor();
        self.command_bar = None;
        self.find_mode = None;
        let selected = self.buffer().selected_text();
        let needle = if !selected.is_empty() {
            selected
        } else {
            self.active_editor()
                .tab()
                .find_query
                .clone()
                .unwrap_or_default()
        };
        if !needle.is_empty() {
            self.active_editor_mut().tab_mut().find_query = Some(needle.clone());
            if self.buffer().selected_text() != needle {
                let spans = self.buffer().find_spans(&needle);
                if !spans.is_empty() {
                    let index = self.replace_index(&needle, &spans);
                    let (start, end) = spans[index];
                    self.buffer_mut().select_span(start, end);
                }
            }
            let spans = self.buffer().find_spans(&needle);
            if spans.is_empty() {
                self.message = Some("Not found".to_string());
            } else {
                let index = self.replace_index(&needle, &spans);
                self.message = Some(format!("{} of {}", index + 1, spans.len()));
            }
        }
        self.replace_mode = Some(ReplaceMode {
            needle,
            replacement,
            undos: 0,
            scope: ReplaceScope::Buffer,
        });
        self.remember_replacement();
    }

    fn open_file_replace(&mut self, replacement: &str) {
        if !self.explorer.has_file_hits() {
            self.message = Some("Still searching".to_string());
            return;
        }
        let Some(needle) = self.file_find.as_ref().map(|search| search.query.clone()) else {
            self.message = Some("Nothing to replace".to_string());
            return;
        };
        let replacement = if replacement.is_empty() {
            self.file_replace_text.clone()
        } else {
            replacement.to_string()
        };
        self.file_replace_text = replacement.clone();
        self.command_bar = None;
        self.find_mode = None;
        self.replace_mode = Some(ReplaceMode {
            needle,
            replacement,
            undos: 0,
            scope: ReplaceScope::Files,
        });
    }

    /// Keeps this tab's last replacement, including an empty one used to delete.
    fn remember_replacement(&mut self) {
        let Some(mode) = self.replace_mode.as_ref() else {
            return;
        };
        let text = mode.replacement.clone();
        if mode.searches_files() {
            self.file_replace_text = text;
        } else {
            self.active_editor_mut().tab_mut().replace_text = text;
        }
    }

    fn handle_replace(&mut self, action: ReplaceAction) {
        match action {
            ReplaceAction::Close => self.replace_mode = None,
            ReplaceAction::Submit => {
                if self.replacing_files() {
                    self.apply_file_replace();
                } else {
                    self.replace_mode = None;
                }
            }
            ReplaceAction::Insert(text) => {
                if let Some(mode) = self.replace_mode.as_mut() {
                    mode.replacement.push_str(&text);
                }
                self.remember_replacement();
            }
            ReplaceAction::Backspace => {
                if let Some(mode) = self.replace_mode.as_mut() {
                    mode.replacement.pop();
                }
                self.remember_replacement();
            }
            ReplaceAction::Undo => self.undo_replace(),
            ReplaceAction::Next => self.replace_from_mode(false),
            ReplaceAction::All => self.replace_from_mode(true),
        }
    }

    fn replace_from_mode(&mut self, all: bool) {
        let Some(mode) = self.replace_mode.clone() else {
            return;
        };
        if mode.searches_files() {
            self.apply_file_replace();
            return;
        }
        if mode.needle.is_empty() {
            self.message = Some("Nothing to replace".to_string());
            return;
        }
        self.active_editor_mut().tab_mut().find_query = Some(mode.needle.clone());
        match self.replace_query(&mode.replacement, all) {
            Ok(()) => {
                if let Some(mode) = self.replace_mode.as_mut() {
                    mode.undos += 1;
                }
            }
            Err(message) => self.message = Some(message),
        }
    }

    fn undo_replace(&mut self) {
        let pending = self
            .replace_mode
            .as_ref()
            .map(|mode| mode.undos)
            .unwrap_or(0);
        if pending == 0 {
            self.message = Some("Nothing to undo".to_string());
            return;
        }
        let undone = self.buffer_mut().undo();
        self.note_buffer_change();
        if undone {
            if let Some(mode) = self.replace_mode.as_mut() {
                mode.undos = mode.undos.saturating_sub(1);
            }
            self.message = Some("Undid replace".to_string());
        }
    }

    fn apply_file_replace(&mut self) {
        let Some(mode) = self.replace_mode.clone() else {
            return;
        };
        if !self.explorer.has_file_hits() {
            self.message = Some("Still searching".to_string());
            return;
        }
        let marked = self.explorer.marked_count() > 0;
        let paths = self.explorer.files_to_replace();
        if paths.is_empty() {
            self.message = Some(if marked {
                "Nothing selected matches".to_string()
            } else {
                "Nothing to replace".to_string()
            });
            return;
        }
        self.file_replace_text = mode.replacement.clone();
        let mut buffer_matches = 0;
        let mut buffer_files = 0;
        let mut disk = Vec::new();
        for rel in paths {
            match self.replace_open_file(&rel, &mode.needle, &mode.replacement) {
                Some(0) => {}
                Some(count) => {
                    buffer_matches += count;
                    buffer_files += 1;
                }
                None => disk.push(rel),
            }
        }
        self.replace_mode = None;
        if disk.is_empty() {
            self.replace_notice = Some(replaced_message(buffer_matches, buffer_files));
            self.refresh_file_find();
            return;
        }
        self.replace_buffers = (buffer_matches, buffer_files);
        self.file_replace_generation = self.file_replace_generation.wrapping_add(1);
        self.jobs.push(Job::ReplaceFiles {
            root: self.explorer.root.clone(),
            query: mode.needle,
            replacement: mode.replacement,
            generation: self.file_replace_generation,
            files: disk,
        });
        self.message = Some("Replacing…".to_string());
    }

    /// `Some` when `rel` is open in a tab. The count is how many matches changed.
    fn replace_open_file(&mut self, rel: &Path, query: &str, replacement: &str) -> Option<usize> {
        let abs = self.explorer.root.join(rel);
        let tab_id = self.tab_with_path(&abs)?;
        let tab = self.find_tab_mut(tab_id)?;
        let count = tab.buffer.replace_all(query, replacement);
        if count > 0 {
            tab.dirty = tab.buffer.fingerprint() != tab.saved_fingerprint;
        }
        self.sync_tab_syntax(tab_id);
        Some(count)
    }

    fn finish_file_replace(
        &mut self,
        generation: u64,
        matches: usize,
        files: usize,
        errors: Vec<String>,
    ) {
        if generation != self.file_replace_generation {
            return;
        }
        let (buffer_matches, buffer_files) = self.replace_buffers;
        self.replace_buffers = (0, 0);
        let mut message = replaced_message(buffer_matches + matches, buffer_files + files);
        if let Some(err) = errors.first() {
            message = format!("{message}. {err}");
        }
        self.replace_notice = Some(message);
        self.refresh_file_find();
    }

    /// Selected text and the replacement being typed. The selected text is cut
    /// off with `...` when it is long. The arrow is always between them.
    pub fn replace_parts(&self) -> Option<(String, String)> {
        let mode = self.replace_mode.as_ref()?;
        let selected = self.buffer().selected_text();
        let source = if mode.searches_files() || selected.is_empty() {
            mode.needle.as_str()
        } else {
            selected.as_str()
        };
        Some((
            truncate_end(source, Self::REPLACE_PREVIEW),
            mode.replacement.clone(),
        ))
    }

    /// `selected → new`, ready to type even when the new word is still empty.
    pub fn replace_field(&self) -> String {
        self.replace_parts()
            .map(|(head, replacement)| format!("{head} → {replacement}"))
            .unwrap_or_default()
    }

    fn open_command_bar(&mut self) {
        if self.file_picker.is_some() {
            self.close_picker();
        }
        self.find_mode = None;
        self.replace_mode = None;
        let context = if self.explorer.open && self.explorer.focused {
            CommandContext::Explorer
        } else {
            CommandContext::Editor
        };
        self.command_bar = Some(CommandBar {
            context,
            files: context == CommandContext::Explorer && self.explorer.selecting,
            ..CommandBar::default()
        });
    }

    /// An exact name match wins over the highlighted suggestion, so `goto 42` works without arrowing.
    /// A bare number is shorthand for `goto <number>` while an editor is focused.
    /// Commands that belong to the other surface are refused instead of being hinted.
    fn submit_command(&mut self) {
        let Some(bar) = self.command_bar.as_ref() else {
            return;
        };
        let context = bar.context;
        let input = bar.input.trim().to_string();
        let name = bar.query().to_lowercase();
        let arg = bar.argument_slot().map(str::to_string);
        let files = bar.files;
        let recent = self.recent_for(context);
        let highlighted = bar.selected(recent).map(|spec| spec.id);

        if context == CommandContext::Editor && is_line_number(&input) {
            self.command_bar = None;
            self.finish_command(spec(CommandId::GotoLine), Some(input.trim()), context);
            return;
        }

        if let Some(spec) = find_command(&name, context, files) {
            if spec.id == CommandId::Workspace {
                self.submit_workspace(arg, context);
                return;
            }
            self.dispatch_spec(spec, arg, context);
            return;
        }
        if !name.is_empty() && is_known_name(&name) {
            self.message = Some(unavailable_reason(&name, context));
            return;
        }
        if let Some(id) = highlighted {
            self.dispatch_spec(spec(id), arg, context);
            return;
        }
        self.message = Some(format!("Unknown command: {name}"));
    }

    /// `workspace` with no path lists saved folders. A typed path opens that folder.
    fn submit_workspace(&mut self, arg: Option<String>, context: CommandContext) {
        let Some(arg) = arg else {
            if let Some(bar) = self.command_bar.as_mut() {
                bar.set_input("workspace ");
                bar.selected = 0;
                bar.prompted = Some(CommandId::Workspace);
            }
            return;
        };
        let chosen = if arg.is_empty() {
            let rows = self.workspace_choices().unwrap_or_default();
            let index = self
                .command_bar
                .as_ref()
                .map(|bar| bar.selected)
                .unwrap_or(0);
            match rows.get(index.min(rows.len().saturating_sub(1))) {
                Some(path) if !rows.is_empty() => path.clone(),
                _ => {
                    self.message = Some("Enter a folder".to_string());
                    return;
                }
            }
        } else {
            arg
        };
        self.command_bar = None;
        self.finish_command(spec(CommandId::Workspace), Some(&chosen), context);
    }

    fn dispatch_spec(&mut self, spec: &CommandSpec, arg: Option<String>, context: CommandContext) {
        if spec.id == CommandId::Rename && arg.as_ref().is_none_or(|text| text.is_empty()) {
            self.prefill_rename();
            return;
        }
        if spec.arg.is_some()
            && !crate::command::optional_arg(spec.id)
            && arg.as_ref().is_none_or(|text| text.is_empty())
        {
            if let Some(bar) = self.command_bar.as_mut() {
                bar.set_input(completed_input(spec));
                bar.selected = 0;
                bar.prompted = Some(spec.id);
            }
            return;
        }
        self.command_bar = None;
        self.finish_command(spec, arg.as_deref(), context);
    }

    /// Bare `rename` + `Enter`: the bar reads `rename <current name>` to edit in place.
    fn prefill_rename(&mut self) {
        let source = if self.explorer.root.is_dir() {
            self.check_preview_command(CommandId::Rename)
                .and_then(|()| self.rename_source())
        } else {
            Err("No workspace folder is open".to_string())
        };
        let (name, stem) = match source {
            Ok(path) => {
                let name = file_label(Some(&path));
                let stem = if path.is_dir() {
                    None
                } else {
                    crate::line_edit::stem_end(&name)
                };
                (name, stem)
            }
            Err(message) => {
                self.command_bar = None;
                self.message = Some(message);
                return;
            }
        };
        if let Some(bar) = self.command_bar.as_mut() {
            bar.set_input(format!("rename {name}"));
            // Like VS Code selecting the stem: the cursor sits before the extension.
            bar.cursor = stem.map(|stem| "rename ".len() + stem);
            bar.selected = 0;
            bar.prompted = Some(CommandId::Rename);
        }
    }

    fn finish_command(&mut self, spec: &CommandSpec, arg: Option<&str>, context: CommandContext) {
        if spec.id != CommandId::Save {
            self.cancel_resume();
        }
        match self.run_command(spec.id, arg) {
            Ok(()) => match context {
                CommandContext::Editor => self.recent_command = Some(spec.id),
                CommandContext::Explorer => self.recent_explorer = Some(spec.id),
            },
            Err(message) => self.message = Some(message),
        }
    }

    fn run_command(&mut self, id: CommandId, arg: Option<&str>) -> Result<(), String> {
        self.check_preview_command(id)?;
        if crate::command::manages_files(id) && !self.explorer.selecting {
            return Err(format!("{} applies in FILE mode", spec(id).name));
        }
        match id {
            CommandId::Quit => self.request_quit(),
            CommandId::Undo => self.edit(|buffer| {
                buffer.undo();
            }),
            CommandId::Redo => self.edit(|buffer| {
                buffer.redo();
            }),
            CommandId::SelectAll => self.buffer_mut().select_all(),
            CommandId::Deselect => self.deselect(),
            CommandId::Indent => self.edit(|buffer| buffer.indent()),
            CommandId::Outdent => self.edit(|buffer| buffer.outdent()),
            CommandId::GotoLine => {
                let line = arg
                    .and_then(|a| a.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("Invalid line number: {}", arg.unwrap_or("")))?;
                self.buffer_mut().goto_line(line - 1);
            }
            CommandId::Find => self.open_find_mode(arg.unwrap_or("")),
            CommandId::Replace => self.open_replace_mode(arg.unwrap_or("")),
            CommandId::ToggleExplorer => self.toggle_sidebar(),
            CommandId::Reveal => self.reveal_focused_file()?,
            CommandId::SidebarWider => self.resize_sidebar(true),
            CommandId::SidebarNarrower => self.resize_sidebar(false),
            CommandId::SplitRight => self.split(Axis::Horizontal),
            CommandId::SplitDown => self.split(Axis::Vertical),
            CommandId::Close => self.request_close()?,
            CommandId::CloseAll => self.request_close_batch(CloseBatch::All),
            CommandId::CloseView => self.request_close_batch(CloseBatch::View(self.active)),
            CommandId::TabPrev => self.cycle_tab(false),
            CommandId::TabNext => self.cycle_tab(true),
            CommandId::DiagnosticNext => self.goto_diagnostic(true),
            CommandId::DiagnosticPrev => self.goto_diagnostic(false),
            CommandId::Hover => self.show_hover(),
            CommandId::GotoDefinition => self.goto_definition(),
            CommandId::GotoReferences => self.goto_references(),
            CommandId::MatchBracket => self.match_bracket(false),
            CommandId::NextBracket => self.jump_bracket(true),
            CommandId::PrevBracket => self.jump_bracket(false),
            CommandId::SelectBracket => self.match_bracket(true),
            CommandId::SelectInside => self.select_inside(),
            CommandId::SelectInsideOuter => self.step_inside_nest(1),
            CommandId::SelectInsideInner => self.step_inside_nest(-1),
            CommandId::SelectInsideQuotes => self.select_inside_quotes(),
            CommandId::SelectInsideParens => self.select_inside_pair('(', ')'),
            CommandId::SelectInsideBraces => self.select_inside_pair('{', '}'),
            CommandId::SelectInsideBrackets => self.select_inside_pair('[', ']'),
            CommandId::FindNext => self.find_adjacent(true)?,
            CommandId::FindPrevious => self.find_adjacent(false)?,
            CommandId::Pane => self.start_pane_select(),
            CommandId::Complete => self.complete_now(),
            CommandId::Comment => self.toggle_comment(),
            CommandId::ConvertKeyboard => self.handle(SemanticAction::ConvertKeyboard),
            CommandId::MoveLineUp => self.handle(SemanticAction::MoveLine { down: false }),
            CommandId::MoveLineDown => self.handle(SemanticAction::MoveLine { down: true }),
            CommandId::DeleteLine => self.handle(SemanticAction::DeleteLine),
            CommandId::DuplicateLineUp => {
                self.handle(SemanticAction::DuplicateLine { down: false })
            }
            CommandId::DuplicateLineDown => {
                self.handle(SemanticAction::DuplicateLine { down: true })
            }
            CommandId::RenameSymbol => self.rename_symbol(arg.unwrap_or("")),
            CommandId::Format => self.format_document(),
            CommandId::CodeAction => self.code_action(),
            CommandId::JumpBack => self.jump_back(),
            CommandId::JumpForward => self.jump_forward(),
            CommandId::Copy => self.copy()?,
            CommandId::Cut => self.cut()?,
            CommandId::Paste => self.paste()?,
            CommandId::CopyName => self.copy_location(CopyKind::Name)?,
            CommandId::CopyPath => self.copy_location(CopyKind::Path)?,
            CommandId::CopyRelativePath => self.copy_location(CopyKind::Relative)?,
            CommandId::Save => {
                let follow = self.resume.take();
                self.save_focused(arg.map(PathBuf::from), follow)?;
            }
            CommandId::Reload => self.reload_file(arg),
            CommandId::Encoding => self.set_encoding(arg),
            CommandId::NewFile => self.begin_create(arg.unwrap_or(""), false)?,
            CommandId::NewFolder => self.begin_create(arg.unwrap_or(""), true)?,
            CommandId::Select => self.enter_select(),
            CommandId::Filter => self.explorer.start_filter(),
            CommandId::Move => self.begin_move(arg.unwrap_or(""))?,
            CommandId::Delete => self.begin_delete()?,
            CommandId::Rename => self.begin_rename(arg.unwrap_or(""))?,
            CommandId::Settings => {
                self.close_picker();
                self.about = false;
                self.settings = Some(crate::settings::Page::new());
                self.find_lsp_programs(false);
            }
            CommandId::About => {
                self.close_picker();
                self.settings = None;
                self.about = true;
            }
            CommandId::Agent => self.toggle_agent(),
            CommandId::AgentNew => self.clear_agent_chat(),
            CommandId::AgentTaller | CommandId::AgentShorter => {
                if self.focus() != Focus::Agent {
                    self.focus_agent();
                }
                self.resize_agent(id == CommandId::AgentTaller);
            }
            CommandId::FilePicker => self.open_file_picker(),
            CommandId::Workspace => self.request_workspace(arg.unwrap_or(""))?,
            CommandId::Diff => self.toggle_diff(),
            CommandId::ShowHidden => self.toggle_hidden(),
            CommandId::BracketMatch => self.toggle_bracket_pref(false),
            CommandId::BracketColors => self.toggle_bracket_pref(true),
            CommandId::DoubleEsc => self.toggle_double_esc(),
            CommandId::EdgeMargin => self.toggle_edge_margin(),
            CommandId::EdgeMarginSize => self.set_edge_margin_size(arg)?,
            CommandId::Modeless => self.toggle_modeless(),
            CommandId::ModeHints => self.toggle_mode_hints(),
            CommandId::SaveClose => {
                let follow = if self.only_tab() {
                    Pending::Quit
                } else {
                    Pending::Close
                };
                self.resume = None;
                self.save_focused(None, Some(follow))?;
            }
            CommandId::CloseOrQuit => {
                if self.only_tab() {
                    self.request_quit();
                } else {
                    self.request_close()?;
                }
            }
            CommandId::KeyStyle => self.set_key_style(arg)?,
            CommandId::CopyLine
            | CommandId::CutLine
            | CommandId::PasteAfter
            | CommandId::PasteBefore
            | CommandId::HalfPageDown
            | CommandId::HalfPageUp
            | CommandId::CopyWord
            | CommandId::CutWord
            | CommandId::SelectWord
            | CommandId::CopyAll => {
                if self.editor_prefs.modeless {
                    return Err(format!("{} applies with Modeless off", spec(id).name));
                }
                self.run_modal_command(id);
            }
            CommandId::ModeNormal
            | CommandId::ModeInsert
            | CommandId::ModeVisual
            | CommandId::ModeVisualLine
            | CommandId::InsertAfter
            | CommandId::InsertLineStart
            | CommandId::InsertLineEnd
            | CommandId::OpenLineBelow
            | CommandId::OpenLineAbove
            | CommandId::SwapSelectionEnds
            | CommandId::ChangeSelection
            | CommandId::Keys => {
                if self.editor_prefs.modeless {
                    return Err(format!("{} applies with Modeless off", spec(id).name));
                }
                self.run_modal_command(id);
            }
            CommandId::LspRestart => self.restart_current_server(),
            CommandId::Focus => self.toggle_focus(),
            CommandId::Preview => self.open_preview(arg.unwrap_or(""))?,
        }
        Ok(())
    }

    fn toggle_focus(&mut self) {
        self.focus_mode = !self.focus_mode;
        if self.focus_mode {
            self.explorer.blur();
            self.end_file_mode();
            self.message = Some("Focus on".to_string());
        } else {
            self.message = Some("Focus off".to_string());
        }
    }

    fn toggle_diff(&mut self) {
        if self.show_diff {
            self.show_diff = false;
            self.diff_announce = None;
            self.message = Some("Diff hidden".to_string());
            return;
        }
        self.show_diff = true;
        for editor in &mut self.editors {
            for tab in &mut editor.tabs {
                tab.diff = None;
            }
        }
        self.diff_inflight.clear();
        let tab_id = self.active_tab_id();
        let fingerprint = self.find_tab(tab_id).map(|tab| tab.buffer.fingerprint());
        if self.find_tab(tab_id).is_some_and(|tab| tab.path.is_some()) {
            self.message = Some("Diff on".to_string());
            self.diff_announce = fingerprint.map(|fingerprint| (tab_id, fingerprint));
        } else {
            self.message = Some("No file to compare".to_string());
            self.diff_announce = None;
        }
        let ids: Vec<TabId> = self
            .editors
            .iter()
            .flat_map(|editor| editor.tabs.iter().map(|tab| tab.id))
            .collect();
        for id in ids {
            self.request_diff(id);
        }
    }

    fn request_diff(&mut self, tab_id: TabId) {
        if !self.show_diff || self.diff_inflight.contains_key(&tab_id) {
            return;
        }
        let generation = self.diff_generation;
        let Some((path, fingerprint, text)) = self.find_tab(tab_id).and_then(|tab| {
            let path = tab.path.clone()?;
            let fingerprint = tab.buffer.fingerprint();
            let fresh = tab
                .diff
                .as_ref()
                .is_some_and(|cached| cached.path == path && cached.fingerprint == fingerprint);
            if fresh {
                None
            } else {
                Some((path, fingerprint, tab.buffer.rope().clone()))
            }
        }) else {
            return;
        };
        self.diff_generation = generation.wrapping_add(1);
        self.diff_inflight.insert(tab_id, (generation, fingerprint));
        self.jobs.push(Job::GitDiff {
            tab_id,
            path,
            text,
            fingerprint,
            generation,
        });
    }

    fn finish_diff(
        &mut self,
        tab_id: TabId,
        path: PathBuf,
        generation: u64,
        fingerprint: u64,
        result: DiffResult,
    ) {
        if self
            .diff_inflight
            .get(&tab_id)
            .is_none_or(|(current, _)| *current != generation)
        {
            return;
        }
        self.diff_inflight.remove(&tab_id);
        if !self.show_diff {
            return;
        }
        let matches = self.find_tab(tab_id).is_some_and(|tab| {
            tab.path.as_ref() == Some(&path) && tab.buffer.fingerprint() == fingerprint
        });
        if matches {
            if let Some(tab) = self.find_tab_mut(tab_id) {
                tab.diff = Some(CachedDiff {
                    path,
                    fingerprint,
                    result: result.clone(),
                });
            }
        }
        self.request_diff(tab_id);
        if self
            .diff_announce
            .is_some_and(|(id, announced)| id == tab_id && announced != fingerprint)
        {
            self.diff_announce = None;
        }
        if self.diff_announce == Some((tab_id, fingerprint)) && matches {
            self.diff_announce = None;
            if let DiffResult::Diff(diff) = &result
                && !diff.is_empty()
            {
                return;
            }
            self.message = Some(diff_message(&result));
        }
    }

    fn edit(&mut self, f: impl FnOnce(&mut Buffer)) {
        f(&mut self.active_editor_mut().tab_mut().buffer);
        self.note_buffer_change();
    }

    fn note_buffer_change(&mut self) {
        let tab_id = self.active_tab_id();
        self.note_tab_change(tab_id);
    }

    fn note_tab_change(&mut self, tab_id: TabId) {
        if let Some(tab) = self.find_tab_mut(tab_id) {
            tab.dirty = tab.buffer.fingerprint() != tab.saved_fingerprint;
        }
        self.sync_tab_syntax(tab_id);
        self.request_diff(tab_id);
    }

    fn editor_mut(&mut self, id: EditorId) -> Option<&mut Editor> {
        self.editors.iter_mut().find(|editor| editor.id == id)
    }

    /// In Insert, a plain move or page drops a selection kept from Visual `i`
    /// without deleting it, so the caret can leave the highlight.
    fn collapse_insert_selection(&mut self, extend: bool) {
        if extend {
            return;
        }
        if self
            .modal()
            .is_some_and(|state| state.mode == crate::modal::EditMode::Insert)
        {
            self.buffer_mut().deselect();
        }
    }

    /// `deselect` / `Ctrl+D`: clears the selection, sticky or live.
    fn deselect(&mut self) {
        if !self.buffer_mut().deselect() {
            self.message = Some("Nothing selected".to_string());
        }
    }

    fn copy(&mut self) -> Result<(), String> {
        let text = self.buffer().copy_text();
        let count = text.chars().count();
        self.clipboard.set_text(text)?;
        self.message = Some(format!("Copied {count} characters"));
        Ok(())
    }

    /// The file or folder that `copy-name` and friends describe: the focused explorer
    /// row, the source of a focused preview, or the focused tab's file.
    fn copy_target(&self) -> Result<PathBuf, String> {
        if self.explorer.open && self.explorer.focused {
            let rel = self
                .explorer
                .selected()
                .ok_or_else(|| "Nothing selected in the explorer".to_string())?;
            return Ok(self.explorer.root.join(rel));
        }
        let tab = match self.preview(self.active) {
            Some(preview) => self
                .find_tab(preview.source)
                .ok_or_else(|| "Nothing to copy".to_string())?,
            None => self.active_editor().tab(),
        };
        tab.path
            .clone()
            .ok_or_else(|| "This buffer has no file yet; save it first".to_string())
    }

    /// `copy-name`, `copy-path`, and `copy-relative-path`.
    fn copy_location(&mut self, kind: CopyKind) -> Result<(), String> {
        let target = self.copy_target()?;
        let absolute = std::path::absolute(&target)
            .map_err(|err| format!("Cannot resolve {}: {err}", target.display()))?;
        let absolute = crate::agent::strip_verbatim(&absolute);
        let text = match kind {
            CopyKind::Name => absolute
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| absolute.display().to_string()),
            CopyKind::Path => absolute.display().to_string(),
            CopyKind::Relative => {
                if same_path(&self.explorer.root, &absolute) {
                    ".".to_string()
                } else {
                    let rel = relative_to(&self.explorer.root, &absolute).ok_or_else(|| {
                        format!("{} is outside the workspace", file_label(Some(&absolute)))
                    })?;
                    display_rel(&rel)
                }
            }
        };
        self.clipboard.set_text(text.clone())?;
        self.message = Some(format!("Copied {}", truncate_start(&text, COPY_SHOWN)));
        Ok(())
    }

    fn cut(&mut self) -> Result<(), String> {
        let text = self.buffer().copy_text();
        let count = text.chars().count();
        self.clipboard.set_text(text)?;
        self.edit(|buffer| {
            buffer.cut_text();
        });
        self.message = Some(format!("Cut {count} characters"));
        Ok(())
    }

    fn paste(&mut self) -> Result<(), String> {
        let text = self.clipboard.get_text()?;
        if text.is_empty() {
            return Err("Clipboard is empty".to_string());
        }
        self.edit(|buffer| buffer.insert_text(&text));
        Ok(())
    }

    fn enter_select(&mut self) {
        self.explorer.enter_select();
        self.message =
            Some("space marks   shift+↑↓ covers   shift+space commands   esc clears".to_string());
    }

    fn end_file_mode(&mut self) {
        self.explorer.leave_file_mode();
    }

    fn commit_marks(&mut self) -> Result<(), String> {
        if !self.explorer.selecting && !self.filtering() {
            return Ok(());
        }
        let Some((name, marked)) = self.explorer.commit_mark() else {
            return Err("Nothing to select".to_string());
        };
        let count = self.explorer.marked_count();
        self.message = Some(match (marked, count) {
            (true, 0 | 1) => format!("Marked {name}"),
            (true, n) => format!("Marked {name} ({n})"),
            (false, 0) => format!("Unmarked {name}"),
            (false, n) => format!("Unmarked {name} ({n})"),
        });
        Ok(())
    }

    /// The entry `rename` acts on: the focused explorer row, the source of a focused
    /// preview, or the file being edited. Refuses an untitled or unsaved buffer, a file
    /// outside the workspace, and no open folder.
    fn rename_source(&self) -> Result<PathBuf, String> {
        let root = &self.explorer.root;
        if root.as_os_str().is_empty() {
            return Err("No workspace folder is open".to_string());
        }
        if self.explorer.open && self.explorer.focused {
            let rel = self.explorer.selected().ok_or("Nothing to rename")?;
            return abs_in(root, rel);
        }
        let tab = match self.preview(self.active) {
            Some(preview) => self
                .find_tab(preview.source)
                .ok_or_else(|| "Nothing to rename".to_string())?,
            None => self.active_editor().tab(),
        };
        let path = tab
            .path
            .as_deref()
            .ok_or_else(|| "This buffer has no file yet; save it first".to_string())?;
        if tab.dirty {
            return Err(format!(
                "{} has unsaved changes; save it first",
                file_label(Some(path))
            ));
        }
        let path = std::path::absolute(path)
            .map_err(|err| format!("Cannot resolve {}: {err}", path.display()))?;
        if relative_to(root, &path).is_none() {
            return Err(format!(
                "{} is outside the workspace",
                file_label(Some(&path))
            ));
        }
        Ok(path)
    }

    /// `rename <name>`: a plain name stays in the same folder. A path with `/` (or `\`)
    /// moves the entry, relative to its folder, or to the workspace root with a
    /// leading `/`, the same way `new-file` reads paths. Missing folders are made.
    /// The disk work runs as a background job; `finish_files` updates open tabs.
    fn begin_rename(&mut self, arg: &str) -> Result<(), String> {
        if !self.explorer.root.is_dir() {
            return Err("No workspace folder is open".to_string());
        }
        let from = self.rename_source()?;
        let root = self.explorer.root.clone();
        let arg = arg.trim();
        if arg.is_empty() {
            return Err("Enter a new name".to_string());
        }
        let from_rel = relative_to(&root, &from).ok_or("That path is outside the workspace")?;
        let base = from_rel.parent().map(Path::to_path_buf).unwrap_or_default();
        let rel = if arg.contains(['/', '\\']) {
            new_entry_rel(&base, arg, from.is_dir())?
        } else {
            base.join(single_name(arg)?)
        };
        let to = ensure_inside(&root, &root.join(&rel), false)?;
        if same_path(&from, &to) {
            return Err("That is already the name".to_string());
        }
        if to.starts_with(&from) {
            return Err("A folder cannot move into itself".to_string());
        }
        let shown = display_rel(&rel);
        if std::fs::symlink_metadata(&to).is_ok() && !case_only_rename(&from, &to) {
            return Err(format!("{shown} already exists"));
        }
        self.message = Some(format!("Renaming {} → {shown}…", display_rel(&from_rel)));
        self.jobs.push(Job::Files {
            root,
            change: Change::Rename { from, to },
        });
        Ok(())
    }

    /// Folder a relative `new-file` or `new-folder` path starts from while the explorer
    /// is focused: the focused folder, or the folder holding the focused file.
    /// Workspace-relative; empty means the workspace root.
    fn new_entry_base(&self) -> PathBuf {
        let Some(selected) = self.explorer.selected() else {
            return PathBuf::new();
        };
        let is_dir = self
            .explorer
            .entries()
            .iter()
            .any(|entry| entry.is_dir && entry.path == selected);
        if is_dir {
            selected.to_path_buf()
        } else {
            selected.parent().map(Path::to_path_buf).unwrap_or_default()
        }
    }

    /// `new-file` (`dir: false`) and `new-folder` (`dir: true`). Neither needs FILE mode.
    /// A leading `/` or `\` starts at the workspace root. Otherwise the editor starts
    /// at the root and the explorer starts at the focused folder. Missing folders on the
    /// way are created. The disk work runs as a background job like `rename`.
    fn begin_create(&mut self, arg: &str, dir: bool) -> Result<(), String> {
        let in_explorer = self.explorer.open && self.explorer.focused;
        if dir && !in_explorer {
            return Err("new-folder applies to the explorer".to_string());
        }
        let root = self.explorer.root.clone();
        if root.as_os_str().is_empty() || !root.is_dir() {
            return Err("No workspace folder is open".to_string());
        }
        let base = if in_explorer {
            self.new_entry_base()
        } else {
            PathBuf::new()
        };
        let rel = new_entry_rel(&base, arg, dir)?;
        let path = ensure_inside(&root, &root.join(&rel), false)?;
        let shown = display_rel(&rel);
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(format!("{shown} already exists"));
        }
        self.message = Some(format!("Creating {shown}…"));
        self.jobs.push(Job::Files {
            root,
            change: Change::Create { path, dir },
        });
        Ok(())
    }

    fn begin_move(&mut self, dest_arg: &str) -> Result<(), String> {
        let rels = self.explorer.targets();
        if rels.is_empty() {
            return Err("Nothing to move".to_string());
        }
        let dest = resolve_in_workspace(&self.explorer.root, dest_arg)?;
        let paths = rels
            .iter()
            .map(|rel| abs_in(&self.explorer.root, rel))
            .collect::<Result<Vec<_>, _>>()?;
        self.message = Some("Moving…".to_string());
        self.jobs.push(Job::Files {
            root: self.explorer.root.clone(),
            change: Change::Move { paths, dest },
        });
        Ok(())
    }

    fn begin_delete(&mut self) -> Result<(), String> {
        let rels = self.explorer.targets();
        if rels.is_empty() {
            return Err("Nothing to delete".to_string());
        }
        let paths = rels
            .iter()
            .map(|rel| abs_in(&self.explorer.root, rel))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(name) = self.unsaved_under(&paths) {
            return Err(format!("Cannot delete {name}: unsaved changes"));
        }
        self.remember_sidebar();
        self.explorer.blur();
        self.prompt = Some(Prompt {
            title: " Delete ".to_string(),
            message: delete_message(&self.explorer, &rels),
            buttons: confirm_buttons(),
            selected: 0,
            action: Pending::Delete(paths),
        });
        Ok(())
    }

    fn queue_delete(&mut self, paths: Vec<PathBuf>) {
        self.message = Some(if paths.len() == 1 {
            format!(
                "Deleting {}…",
                file_label(paths.first().map(PathBuf::as_path))
            )
        } else {
            format!("Deleting {} items…", paths.len())
        });
        self.jobs.push(Job::Files {
            root: self.explorer.root.clone(),
            change: Change::Delete(paths),
        });
        self.restore_sidebar_focus();
    }

    fn unsaved_under(&self, paths: &[PathBuf]) -> Option<String> {
        self.editors.iter().find_map(|editor| {
            editor.tabs.iter().find_map(|tab| {
                let path = tab.path.as_deref()?;
                if tab.dirty && paths.iter().any(|target| covers(target, path)) {
                    Some(file_label(Some(path)))
                } else {
                    None
                }
            })
        })
    }

    fn finish_files(&mut self, outcome: crate::services::fs::ChangeOutcome) {
        for (from, to) in &outcome.relocated {
            if let (Some(from_rel), Some(to_rel)) = (
                relative_to(&self.explorer.root, from),
                relative_to(&self.explorer.root, to),
            ) {
                self.explorer.relocate(&from_rel, &to_rel);
            }
            self.retarget_editors(from, to);
            if self.explorer.open
                && let Some(to_rel) = relative_to(&self.explorer.root, to)
                && self.explorer.selected() == Some(to_rel.as_path())
            {
                self.reveal_created = Some(to_rel);
            }
        }
        if !outcome.deleted.is_empty() {
            let rels: Vec<PathBuf> = outcome
                .deleted
                .iter()
                .filter_map(|path| relative_to(&self.explorer.root, path))
                .collect();
            self.explorer.remove_entries(&rels);
            for path in &outcome.deleted {
                self.mark_deleted_editors(path);
            }
        }
        let created = outcome.created.clone();
        self.message = Some(outcome.error.unwrap_or(outcome.summary));
        self.refresh_picker_index();
        self.queue_tree_scan(true);
        if let Some((path, dir)) = created {
            self.reveal_created = self
                .explorer
                .open
                .then(|| relative_to(&self.explorer.root, &path))
                .flatten();
            if !dir {
                let message = self.message.take();
                self.open_path(path);
                if self.message.is_none() {
                    self.message = message;
                }
            }
        }
    }

    fn retarget_editors(&mut self, from: &Path, to: &Path) {
        let mut changed = Vec::new();
        for editor in &mut self.editors {
            for tab in &mut editor.tabs {
                let Some(path) = tab.path.clone() else {
                    continue;
                };
                if let Some(next) = retarget_path(&path, from, to) {
                    tab.path = Some(next);
                    changed.push(tab.id);
                }
            }
        }
        for tab_id in changed {
            self.configure_syntax(tab_id);
            self.request_diff(tab_id);
        }
    }

    fn mark_deleted_editors(&mut self, deleted: &Path) {
        for editor in &mut self.editors {
            for tab in &mut editor.tabs {
                let Some(path) = tab.path.as_deref() else {
                    continue;
                };
                if covers(deleted, path) {
                    tab.saved_fingerprint = tab.buffer.fingerprint().wrapping_add(1);
                    tab.dirty = true;
                }
            }
        }
    }

    /// `explicit` is a path from the `save` command. Without a path, the command bar asks for one.
    fn save_focused(
        &mut self,
        explicit: Option<PathBuf>,
        follow: Option<Pending>,
    ) -> Result<(), String> {
        let path = explicit.or_else(|| self.path().map(Path::to_path_buf));
        let Some(path) = path else {
            self.resume = follow;
            self.command_bar = Some(CommandBar {
                input: "save ".to_string(),
                ..CommandBar::default()
            });
            return Ok(());
        };
        let path = locate(&self.explorer.root, path)?;
        let after = follow.map(pending_after).unwrap_or(AfterSave::Nothing);
        self.queue_save(self.active, self.active_tab_id(), path, after, true);
        Ok(())
    }

    fn queue_save(
        &mut self,
        id: EditorId,
        tab_id: TabId,
        path: PathBuf,
        after: AfterSave,
        format: bool,
    ) {
        if format && self.format_before_save(id, tab_id, path.clone(), after.clone()) {
            return;
        }
        let forced = self.editor_prefs.line_ending.forced();
        let trim = self.file_prefs.trim_trailing_space;
        let final_newline = self.file_prefs.final_newline;
        let Some(readable) = self.find_tab(tab_id).map(|tab| tab.readable) else {
            return;
        };
        if !readable {
            self.message = Some(
                "This file is not loaded. reload <encoding> reads it, for example reload windows-874"
                    .to_string(),
            );
            return;
        }
        let Some(editor) = self.editor_mut(id) else {
            return;
        };
        let Some(tab) = editor.tabs.iter_mut().find(|tab| tab.id == tab_id) else {
            return;
        };
        let encoding = tab.encoding;
        tab.buffer.prepare_for_save(forced, trim, final_newline);
        let fingerprint = tab.buffer.fingerprint();
        let text = tab.buffer.rope().clone();
        let epoch = tab.epoch;
        tab.saving = true;
        tab.path = Some(path.clone());
        let name = file_label(Some(&path));
        self.configure_syntax(tab_id);
        self.request_diff(tab_id);
        self.jobs.push(Job::SaveFile {
            editor_id: id,
            tab_id,
            path,
            text,
            encoding,
            fingerprint,
            epoch,
            after,
        });
        self.message = Some(format!("Saving {name}…"));
    }

    fn jump_bracket(&mut self, forward: bool) {
        self.dismiss_lsp_popups();
        self.clear_snippet();
        let extend = self.modal().is_some_and(|state| state.mode.is_visual());
        if self.buffer_mut().jump_bracket(forward, extend) {
            self.scroll_to_cursor();
        }
    }

    fn match_bracket(&mut self, extend: bool) {
        self.dismiss_lsp_popups();
        self.clear_snippet();
        let target = {
            let tab = self.active_editor().tab();
            let rope = tab.buffer.rope();
            let head = tab.buffer.selection().head;
            let Some((at, bracket)) = crate::buffer::bracket_near(rope, head) else {
                return;
            };
            if let Some(state) = tab.syntax.as_ref().filter(|state| state.has_tree()) {
                state.match_bracket(rope, at)
            } else {
                crate::buffer::scan_bracket(rope, at, bracket)
            }
        };
        let Some(target) = target else {
            return;
        };
        self.buffer_mut().move_to(target, extend);
        self.scroll_to_cursor();
    }

    /// Selects the text inside the nearest enclosing `""` `''` `` ` ` `` `()` `{}` `[]`
    /// pair around the cursor. Again expands to the inside of the next outer pair
    /// in the actual nest, and wraps back to the innermost after the outermost.
    /// Quotes are found on the current line (or by the syntax tree); brackets may
    /// span lines. `<>` is not paired. No enclosing pair leaves a short message.
    /// A successful selection starts Left/Right nest walking (no wrap on arrows).
    fn select_inside(&mut self) {
        self.dismiss_lsp_popups();
        self.clear_snippet();
        let origin = self.buffer().selection().head;
        let (pairs, current) = self.inside_nest_pairs();
        let Some(range) = crate::brackets::next_inside(&pairs, current) else {
            self.message = Some("No enclosing pair".to_string());
            self.modal_state.nest = None;
            return;
        };
        self.buffer_mut().select_span(range.0, range.1);
        self.scroll_to_cursor();
        self.set_inside_nest(pairs, range, origin);
    }

    /// Expand (`dir > 0`) or shrink (`dir < 0`) the `select-inside` nest by one
    /// level. Right is a no-op at the outermost pair. Left at the innermost
    /// descends into a child pair inside the selection when there is one,
    /// otherwise it is a no-op. The nest stays active so the other arrow works.
    fn step_inside_nest(&mut self, dir: i32) {
        self.dismiss_lsp_popups();
        self.clear_snippet();
        let current = {
            let selection = self.buffer().selection();
            (
                selection.anchor.min(selection.head),
                selection.anchor.max(selection.head),
            )
        };
        let origin = self
            .modal_state
            .nest
            .as_ref()
            .map(|nest| nest.origin)
            .unwrap_or(self.buffer().selection().head);
        if let Some(nest) = self.modal_state.nest.clone()
            && nest.index < nest.inners.len()
            && nest.inners[nest.index] == current
        {
            self.step_stored_nest(nest, dir);
            return;
        }
        let (pairs, current) = self.inside_nest_pairs();
        let inners: Vec<(usize, usize)> = pairs.iter().map(|span| span.inner).collect();
        if inners.is_empty() {
            self.message = Some("No enclosing pair".to_string());
            self.modal_state.nest = None;
            return;
        }
        let index = inners.iter().rposition(|&span| span == current);
        match index {
            None => {
                self.buffer_mut().select_span(inners[0].0, inners[0].1);
                self.scroll_to_cursor();
                self.set_inside_nest(pairs, inners[0], origin);
            }
            Some(index) if dir > 0 && index + 1 < inners.len() => {
                let range = inners[index + 1];
                self.buffer_mut().select_span(range.0, range.1);
                self.scroll_to_cursor();
                self.set_inside_nest(pairs, range, origin);
            }
            Some(index) if dir < 0 && index > 0 => {
                let range = inners[index - 1];
                self.buffer_mut().select_span(range.0, range.1);
                self.scroll_to_cursor();
                self.set_inside_nest(pairs, range, origin);
            }
            Some(index) if dir < 0 => {
                self.set_inside_nest(pairs, inners[index], origin);
                if let Some(nest) = self.modal_state.nest.clone() {
                    self.step_stored_nest(nest, dir);
                }
            }
            Some(index) => {
                // Outermost Right: no-op, keep the nest.
                self.set_inside_nest(pairs, inners[index], origin);
            }
        }
    }

    fn step_stored_nest(&mut self, mut nest: crate::modal::InsideNest, dir: i32) {
        if dir > 0 {
            if nest.index + 1 < nest.inners.len() {
                nest.index += 1;
                let range = nest.inners[nest.index];
                self.buffer_mut().select_span(range.0, range.1);
                self.scroll_to_cursor();
                self.modal_state.nest = Some(nest);
            }
            return;
        }
        if nest.index > 0 {
            nest.index -= 1;
            let range = nest.inners[nest.index];
            self.buffer_mut().select_span(range.0, range.1);
            self.scroll_to_cursor();
            self.modal_state.nest = Some(nest);
            return;
        }
        let Some(child) = self.child_inside(nest.inners[0], nest.origin) else {
            return;
        };
        nest.inners.insert(0, child);
        nest.index = 0;
        self.buffer_mut().select_span(child.0, child.1);
        self.scroll_to_cursor();
        self.modal_state.nest = Some(nest);
    }

    /// The inner range of the direct child pair to shrink into, if any.
    fn child_inside(&self, parent: (usize, usize), origin: usize) -> Option<(usize, usize)> {
        let tab = self.active_editor().tab();
        let rope = tab.buffer.rope();
        let quotes = self.quotes_in_range(parent.0, parent.1);
        let literals = tab
            .syntax
            .as_ref()
            .filter(|state| state.has_tree())
            .map(|state| state.literal_ranges(rope, parent.0, parent.1))
            .unwrap_or_default();
        let literal_of = |at: usize| {
            let after = literals.partition_point(|(from, _)| *from <= at);
            (after > 0 && at < literals[after - 1].1).then(|| literals[after - 1])
        };
        let pairs = crate::brackets::pairs_in_range(rope, parent.0, parent.1, &quotes, &literal_of);
        crate::brackets::descend_child(&pairs, origin).map(|span| span.inner)
    }

    fn quotes_in_range(&self, start: usize, end: usize) -> Vec<crate::quotes::QuoteSpan> {
        let tab = self.active_editor().tab();
        let rope = tab.buffer.rope();
        let scanned = crate::quotes::spans_in_range(rope, start, end);
        let Some(syntax) = tab.syntax.as_ref().filter(|state| state.has_tree()) else {
            return scanned;
        };
        scanned
            .into_iter()
            .filter(|span| {
                let at = if span.inner.0 < span.inner.1 {
                    span.inner.0
                } else {
                    span.outer.0
                };
                match syntax.string_span(rope, at) {
                    Some(Some(found)) => {
                        found.outer.0 <= span.outer.0 && span.outer.1 <= found.outer.1
                    }
                    Some(None) => false,
                    None => true,
                }
            })
            .collect()
    }

    /// Enclosing inside-spans around the caret or the mid-point of the selection,
    /// plus the current selection range.
    fn inside_nest_pairs(&self) -> (Vec<crate::brackets::InsideSpan>, (usize, usize)) {
        let tab = self.active_editor().tab();
        let rope = tab.buffer.rope();
        let selection = tab.buffer.selection();
        let current = (
            selection.anchor.min(selection.head),
            selection.anchor.max(selection.head),
        );
        // After an expand the caret may sit on a delimiter; a point inside
        // the selection keeps the nest around the original contents.
        let at = if current.0 < current.1 {
            current.0 + (current.1 - current.0) / 2
        } else {
            selection.head
        };
        let quotes = match tab
            .syntax
            .as_ref()
            .filter(|state| state.has_tree())
            .and_then(|state| state.string_span(rope, at))
        {
            Some(Some(span)) => vec![span],
            Some(None) => Vec::new(),
            None => crate::quotes::enclosing_on_line(rope, at),
        };
        let literals = tab
            .syntax
            .as_ref()
            .filter(|state| state.has_tree())
            .map(|state| state.literal_ranges(rope, 0, rope.len_chars()))
            .unwrap_or_default();
        let literal_of = |at: usize| {
            let after = literals.partition_point(|(from, _)| *from <= at);
            (after > 0 && at < literals[after - 1].1).then(|| literals[after - 1])
        };
        let pairs = crate::brackets::enclosing_inside(rope, at, &quotes, &literal_of);
        (pairs, current)
    }

    fn set_inside_nest(
        &mut self,
        pairs: Vec<crate::brackets::InsideSpan>,
        current: (usize, usize),
        origin: usize,
    ) {
        let inners: Vec<(usize, usize)> = pairs.iter().map(|span| span.inner).collect();
        let index = inners
            .iter()
            .rposition(|&span| span == current)
            .unwrap_or(0);
        self.modal_state.nest = Some(crate::modal::InsideNest {
            inners,
            index,
            origin,
        });
    }

    /// Selects the text inside the quotes around the cursor, like `vi"`. When that is already the
    /// selection, the quote marks are taken in too.
    fn select_inside_quotes(&mut self) {
        self.dismiss_lsp_popups();
        self.clear_snippet();
        let range = {
            let tab = self.active_editor().tab();
            let rope = tab.buffer.rope();
            let selection = tab.buffer.selection();
            let tree = tab
                .syntax
                .as_ref()
                .filter(|state| state.has_tree())
                .and_then(|state| state.string_span(rope, selection.head));
            let Some(span) = tree.unwrap_or_else(|| crate::quotes::scan_line(rope, selection.head))
            else {
                return;
            };
            let current = (
                selection.anchor.min(selection.head),
                selection.anchor.max(selection.head),
            );
            if current.0 < current.1 && current == span.inner {
                span.outer
            } else {
                span.inner
            }
        };
        self.buffer_mut().select_span(range.0, range.1);
        self.scroll_to_cursor();
    }

    /// Selects the text inside the nearest `open`/`close` pair around the cursor or the
    /// selection, across lines. With a syntax tree, a bracket in a string or comment pairs
    /// only within that same string or comment. Again on that text takes in the brackets;
    /// once more goes back inside.
    fn select_inside_pair(&mut self, open: char, close: char) {
        self.dismiss_lsp_popups();
        self.clear_snippet();
        let range = {
            let tab = self.active_editor().tab();
            let rope = tab.buffer.rope();
            let selection = tab.buffer.selection();
            let (start, end) = (
                selection.anchor.min(selection.head),
                selection.anchor.max(selection.head),
            );
            let literals = tab
                .syntax
                .as_ref()
                .filter(|state| state.has_tree())
                .map(|state| state.literal_ranges(rope, 0, rope.len_chars()))
                .unwrap_or_default();
            let literal_of = |at: usize| {
                let after = literals.partition_point(|(from, _)| *from <= at);
                (after > 0 && at < literals[after - 1].1).then(|| literals[after - 1])
            };
            // Inside a string or comment, its own brackets pair first, then the code around it.
            let pair_from = |home: Option<(usize, usize)>| {
                let counts = |at: usize| literal_of(at) == home;
                crate::brackets::enclosing_pair(rope, start, end, open, close, &counts)
            };
            let home = literal_of(start);
            let found = pair_from(home).or_else(|| home.and_then(|_| pair_from(None)));
            let Some((o, c)) = found else {
                return;
            };
            let (inner, outer) = ((o + 1, c), (o, c + 1));
            if start < end && (start, end) == inner {
                outer
            } else {
                inner
            }
        };
        self.buffer_mut().select_span(range.0, range.1);
        self.scroll_to_cursor();
    }

    /// The auto-indent edit for `Enter` at the current selection.
    fn enter_edit(&self) -> crate::indent::Edit {
        let tab = self.active_editor().tab();
        let rope = tab.buffer.rope();
        let selection = tab.buffer.selection();
        let (from, to) = (selection.from(), selection.to());
        let line_start = rope.line_to_char(rope.char_to_line(from));
        let literal = tab.literal_test(line_start, from + 1);
        let unit = tab.buffer.indent_style().unit();
        let cx = crate::indent::Context {
            language: self.path().and_then(crate::syntax::Language::detect),
            unit: &unit,
            ending: tab.buffer.line_ending().as_str(),
            literal: &literal,
        };
        crate::indent::on_enter(rope, from, to, &cx)
    }

    /// Types closing bracket `c` at the indent of its opener when the line is blank before
    /// the cursor. False when auto indent is off, a snippet is active, text is selected, or
    /// nothing would move, so the plain typing path runs instead.
    fn closer_dedent(&mut self, c: char) -> bool {
        if !matches!(c, ')' | ']' | '}')
            || !self.editor_prefs.auto_indent
            || self.nav.snippet.is_some()
        {
            return false;
        }
        self.buffer_mut().resolve_sticky();
        let edit = {
            let tab = self.active_editor().tab();
            let selection = tab.buffer.selection();
            if !selection.is_empty() {
                return false;
            }
            let at = selection.head;
            let rope = tab.buffer.rope();
            let literal =
                tab.literal_test(at.saturating_sub(crate::brackets::MATCH_SCAN_CHARS), at + 1);
            let unit = tab.buffer.indent_style().unit();
            let cx = crate::indent::Context {
                language: self.path().and_then(crate::syntax::Language::detect),
                unit: &unit,
                ending: tab.buffer.line_ending().as_str(),
                literal: &literal,
            };
            crate::indent::on_closer(rope, at, c, &cx)
        };
        let Some(edit) = edit else {
            return false;
        };
        self.edit(|buffer| buffer.apply_indent_edit(edit));
        true
    }

    fn toggle_comment(&mut self) {
        self.clear_snippet();
        let Some(marker) = self.comment_marker() else {
            self.message = Some("This file has no line comment".to_string());
            return;
        };
        if !self.buffer_mut().toggle_comment(marker) {
            self.message = Some("Nothing to comment".to_string());
        }
    }

    fn comment_marker(&self) -> Option<&'static str> {
        use crate::syntax::Language;
        match Language::detect(self.path()?)? {
            Language::Json
            | Language::Markdown
            | Language::Html
            | Language::Css
            | Language::Xml => None,
            Language::Python
            | Language::Toml
            | Language::Yaml
            | Language::Bash
            | Language::Ruby
            | Language::Elixir
            | Language::PowerShell
            | Language::Make
            | Language::Cmake
            | Language::Hcl
            | Language::GraphQl => Some("#"),
            Language::Lua | Language::Sql | Language::Haskell => Some("--"),
            _ => Some("//"),
        }
    }

    fn start_rename(&mut self) {
        self.dismiss_lsp_popups();
        self.open_command_bar();
        if let Some(bar) = self.command_bar.as_mut() {
            bar.set_input("rename-symbol ");
        }
    }

    fn queue_load(&mut self, id: EditorId, tab_id: TabId, path: PathBuf) {
        self.start_load(
            id,
            tab_id,
            path,
            LoadKind::Open {
                encoding: None,
                place: None,
                focus: true,
            },
            false,
        );
    }

    fn reload_file(&mut self, arg: Option<&str>) {
        let encoding = match arg.map(str::trim).filter(|text| !text.is_empty()) {
            None => None,
            Some(name) => match TextEncoding::parse(name) {
                Some(encoding) => Some(encoding),
                None => {
                    self.message = Some(format!(
                        "Unknown encoding {name}. Use {}",
                        TextEncoding::names()
                    ));
                    return;
                }
            },
        };
        let tab_id = self.active_tab_id();
        let Some(tab) = self.find_tab(tab_id) else {
            return;
        };
        if tab.path.is_none() {
            self.message = Some("No file to reload".to_string());
            return;
        }
        if tab.dirty {
            self.show_prompt(
                tab_id,
                Pending::Reload {
                    encoding,
                    stamp: None,
                },
            );
            return;
        }
        let encoding = encoding.or(Some(tab.encoding));
        self.queue_reload(tab_id, encoding, None);
    }

    fn set_encoding(&mut self, arg: Option<&str>) {
        let Some(name) = arg.map(str::trim).filter(|text| !text.is_empty()) else {
            self.message = Some(format!("Encoding {}", self.encoding_label()));
            return;
        };
        let Some(encoding) = TextEncoding::parse(name) else {
            self.message = Some(format!(
                "Unknown encoding {name}. Use {}",
                TextEncoding::names()
            ));
            return;
        };
        let tab_id = self.active_tab_id();
        let Some(readable) = self.find_tab(tab_id).map(|tab| tab.readable) else {
            return;
        };
        if !readable {
            self.message = Some(
                "reload <encoding> reads this file, for example reload windows-874".to_string(),
            );
            return;
        }
        if let Some(tab) = self.find_tab_mut(tab_id) {
            tab.encoding = encoding;
        }
        self.message = Some(format!(
            "Encoding set to {}. The next save writes it",
            encoding.label()
        ));
    }

    fn queue_reload(
        &mut self,
        tab_id: TabId,
        encoding: Option<TextEncoding>,
        noticed: Option<FileStamp>,
    ) {
        let Some(tab) = self.find_tab(tab_id) else {
            return;
        };
        let Some(path) = tab.path.clone() else {
            self.message = Some("No file to reload".to_string());
            return;
        };
        if !tab.readable && encoding.is_none() {
            self.message = Some(
                "This file is not UTF-8. reload <encoding> reads it, for example reload windows-874"
                    .to_string(),
            );
            return;
        }
        let (line, col) = tab.buffer.cursor_line_char();
        let Some(editor_id) = self.pane_of(tab_id) else {
            return;
        };
        self.start_load(
            editor_id,
            tab_id,
            path,
            LoadKind::Reload {
                line,
                col,
                encoding,
                noticed,
            },
            false,
        );
    }

    /// `quiet` skips the status line. Session restore opens several files at once.
    fn start_load(
        &mut self,
        id: EditorId,
        tab_id: TabId,
        path: PathBuf,
        kind: LoadKind,
        quiet: bool,
    ) {
        let Some(editor) = self.editor_mut(id) else {
            return;
        };
        let Some(index) = editor.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        let focus = matches!(kind, LoadKind::Open { focus: true, .. });
        if focus {
            editor.active = index;
        }
        let tab = &mut editor.tabs[index];
        tab.loading = true;
        tab.load_generation = tab.load_generation.wrapping_add(1);
        tab.load_baseline = tab.buffer.fingerprint();
        let generation = tab.load_generation;
        let name = file_label(Some(&path));
        let reloading = matches!(kind, LoadKind::Reload { .. });
        self.jobs.push(Job::LoadFile {
            editor_id: id,
            tab_id,
            path,
            generation,
            kind,
        });
        if focus {
            self.active = id;
            self.explorer.blur();
            self.end_file_mode();
        }
        if !quiet {
            self.message = Some(if reloading {
                format!("Reloading {name}…")
            } else {
                format!("Opening {name}…")
            });
        }
    }

    fn open_path(&mut self, path: PathBuf) {
        self.open_at(path, None);
    }

    /// Opens `path`. `line` is 1-based and moves the cursor when the file is already open.
    /// A file that still has to load keeps the line in the load request.
    fn open_at(&mut self, path: PathBuf, line: Option<usize>) {
        self.leave_preview_window();
        let path = crate::agent::strip_verbatim(&path);
        self.remember_file(&path);
        if let Some(tab_id) = self.tab_with_path(&path) {
            self.focus_tab(tab_id);
            self.explorer.blur();
            self.end_file_mode();
            if let Some(line) = line.filter(|n| *n > 0) {
                self.buffer_mut().goto_line(line - 1);
            }
            return;
        }
        self.remember_sidebar();
        let reuse = {
            let tab = self.active_editor().tab();
            tab.path.is_none() && !tab.dirty
        };
        let pane = self.active;
        let tab_id = if reuse {
            self.active_tab_id()
        } else {
            self.push_tab(pane)
        };
        self.start_load(
            pane,
            tab_id,
            path,
            LoadKind::Open {
                encoding: None,
                place: line.filter(|n| *n > 0).map(|line| (line - 1, 0)),
                focus: true,
            },
            false,
        );
    }

    fn tab_with_path(&self, path: &Path) -> Option<TabId> {
        self.editors.iter().find_map(|editor| {
            editor
                .tabs
                .iter()
                .find(|tab| {
                    tab.path
                        .as_deref()
                        .is_some_and(|open| same_path(open, path))
                })
                .map(|tab| tab.id)
        })
    }

    fn request_workspace(&mut self, raw: &str) -> Result<(), String> {
        let path = resolve_workspace(&self.explorer.root, raw)?;
        if crate::session::same_directory(&path, &self.explorer.root) {
            self.message = Some("Already here".to_string());
            return Ok(());
        }
        self.remember_sidebar();
        self.quit_skipped.clear();
        self.begin_workspace(path);
        Ok(())
    }

    fn begin_workspace(&mut self, path: PathBuf) {
        self.continue_workspace(path);
    }

    fn continue_workspace(&mut self, path: PathBuf) {
        if let Some(id) = self.next_unsaved_for_quit() {
            self.show_prompt(id, Pending::Workspace(path));
        } else {
            self.finish_workspace(path);
        }
    }

    /// Writes the folder being left, then opens `path` and restores its session.
    fn finish_workspace(&mut self, path: PathBuf) {
        self.prompt_restore_sidebar = false;
        self.quit_skipped.clear();
        self.resume = None;
        self.queue_session_save();
        self.jobs
            .retain(|job| matches!(job, Job::SaveSession { .. }));
        self.reset_workspace_runtime();
        let restored = self
            .saved_session(&path)
            .is_some_and(|saved| self.install_session(saved));
        if !restored {
            self.install_empty_workspace(&path);
        }
        self.detach_outside_files();
        self.branch = None;
        self.queue_workspace_refresh();
        let name = file_label(Some(&self.explorer.root));
        self.message = Some(format!("Opened {name}"));
    }

    /// A file from the folder just left must not stay open in the folder just opened.
    fn detach_outside_files(&mut self) {
        let root = self.explorer.root.clone();
        let stale: Vec<TabId> = self
            .editors
            .iter()
            .flat_map(|editor| editor.tabs.iter())
            .filter(|tab| {
                tab.path
                    .as_deref()
                    .is_some_and(|path| !inside_workspace(&root, path))
            })
            .map(|tab| tab.id)
            .collect();
        for id in stale {
            let blank = self.style_buffer(Buffer::new());
            let Some(tab) = self.find_tab_mut(id) else {
                continue;
            };
            let width = tab.view.width;
            let height = tab.view.height;
            tab.buffer = blank;
            tab.path = None;
            tab.dirty = false;
            tab.saved_fingerprint = tab.buffer.fingerprint();
            tab.epoch = tab.epoch.wrapping_add(1);
            tab.load_generation = tab.load_generation.wrapping_add(1);
            tab.disk = None;
            tab.loading = false;
            tab.saving = false;
            tab.stat_pending = false;
            tab.readable = true;
            tab.noted_missing = false;
            tab.lsp_edits.clear();
            tab.syntax = None;
            tab.diff = None;
            tab.view.resize(width as u16, height as u16);
        }
    }

    fn queue_session_save(&mut self) {
        let Some(session) = self.session_snapshot() else {
            return;
        };
        self.sessions
            .retain(|saved| !crate::session::same_directory(&saved.root, &session.root));
        self.sessions.insert(0, session.clone());
        self.sessions.truncate(20);
        let Some(dir) = self.appearance.config_dir().map(Path::to_path_buf) else {
            return;
        };
        self.jobs.push(Job::SaveSession {
            path: crate::session::file_in(&dir),
            session,
        });
    }

    fn reset_workspace_runtime(&mut self) {
        self.close_picker();
        self.find_mode = None;
        self.replace_mode = None;
        self.file_find = None;
        self.reveal_find = None;
        self.reveal_file = None;
        self.reveal_created = None;
        self.replace_notice = None;
        self.settings = None;
        self.about = false;
        self.focus_mode = false;
        self.command_bar = None;
        self.prompt = None;
        self.recent_files.clear();
        self.file_index = None;
        self.diff_inflight.clear();
        self.diff_announce = None;
        self.diff_generation = self.diff_generation.wrapping_add(1);
        self.reset_agent();
        self.lsp_docs.clear();
        self.diagnostics = Default::default();
        self.semantic = Default::default();
        self.lsp_servers.clear();
        self.nav = lsp_nav::Nav::default();
        self.lsp_nav_requests.clear();
        self.lsp_requests.clear();
        self.lsp_requests.push(crate::lsp::LspRequest::Reset);
        self.lsp_resetting = true;
    }

    fn reset_agent(&mut self) {
        let turn = self.agent.turn;
        if self.agent.busy {
            if let Some(tx) = &self.agent_tx {
                let _ = tx.send(crate::agent::AgentCommand::Cancel { id: turn });
            }
        }
        self.agent = crate::agent::Panel::default();
        self.agent.turn = turn.wrapping_add(1);
        if self.snackbar.as_ref().is_some_and(|bar| bar.assistant) {
            self.snackbar = None;
        }
    }

    fn install_empty_workspace(&mut self, path: &Path) {
        let open = self.explorer.open;
        let mut explorer = Explorer::new(path.to_path_buf());
        explorer.open = open;
        self.explorer = explorer;
        self.editors.clear();
        let id = EditorId(self.next_id);
        self.next_id += 1;
        let tab = self.alloc_tab(self.style_buffer(Buffer::new()), None);
        self.editors = vec![Editor {
            id,
            tabs: vec![tab],
            active: 0,
        }];
        self.layout = Layout::Leaf(id);
        self.active = id;
    }

    fn queue_workspace_refresh(&mut self) {
        self.queue_tree_scan(false);
        let root = self.explorer.root.clone();
        if !self
            .jobs
            .iter()
            .any(|job| matches!(job, Job::GitBranch(path) if path == &root))
        {
            self.jobs.push(Job::GitBranch(root));
        }
    }

    fn request_quit(&mut self) {
        self.remember_sidebar();
        self.quit_skipped.clear();
        if self.next_unsaved_for_quit().is_some() {
            self.continue_quit();
        } else {
            self.prompt_restore_sidebar = false;
            self.should_quit = true;
        }
    }

    fn continue_quit(&mut self) {
        if let Some(id) = self.next_unsaved_for_quit() {
            self.show_prompt(id, Pending::Quit);
        } else {
            self.should_quit = true;
        }
    }

    fn next_unsaved_for_quit(&self) -> Option<TabId> {
        self.editors.iter().find_map(|editor| {
            editor
                .tabs
                .iter()
                .find(|tab| tab.dirty && !self.quit_skipped.contains(&tab.id))
                .map(|tab| tab.id)
        })
    }

    /// True when one window holds one tab: closing it ends the session.
    fn only_tab(&self) -> bool {
        self.editors.len() == 1 && self.editors[0].tabs.len() == 1
    }

    fn request_close(&mut self) -> Result<(), String> {
        if self.active_editor().tab().dirty {
            self.remember_sidebar();
            self.show_prompt(self.active_tab_id(), Pending::Close);
            return Ok(());
        }
        self.close_active()
    }

    /// `close-all` and `close-view`. Dirty tabs are asked one at a time; clean tabs close after that.
    fn request_close_batch(&mut self, batch: CloseBatch) {
        self.remember_sidebar();
        self.continue_close_batch(batch);
    }

    fn continue_close_batch(&mut self, batch: CloseBatch) {
        if let Some(id) = self.next_dirty_for(batch) {
            self.show_prompt(id, Pending::CloseBatch(batch));
            return;
        }
        self.finish_close_batch(batch);
    }

    /// The focused dirty tab comes first, so the dialog matches the file on screen.
    fn next_dirty_for(&self, batch: CloseBatch) -> Option<TabId> {
        let in_scope = |id: EditorId| match batch {
            CloseBatch::View(pane) => id == pane,
            CloseBatch::All => true,
        };
        if in_scope(self.active) && self.active_editor().tab().dirty {
            return Some(self.active_tab_id());
        }
        self.editors.iter().find_map(|editor| {
            if !in_scope(editor.id) {
                return None;
            }
            editor.tabs.iter().find(|tab| tab.dirty).map(|tab| tab.id)
        })
    }

    fn finish_close_batch(&mut self, batch: CloseBatch) {
        let ids: Vec<TabId> = match batch {
            CloseBatch::View(pane) => self
                .editors
                .iter()
                .find(|editor| editor.id == pane)
                .map(|editor| editor.tabs.iter().map(|tab| tab.id).collect())
                .unwrap_or_default(),
            CloseBatch::All => self
                .editors
                .iter()
                .flat_map(|editor| editor.tabs.iter().map(|tab| tab.id))
                .collect(),
        };
        for id in ids {
            if self.find_tab(id).is_none() {
                continue;
            }
            if let Err(message) = self.close_tab(id) {
                self.message = Some(message);
                break;
            }
        }
        self.restore_sidebar_focus();
    }

    fn remember_sidebar(&mut self) {
        if self.explorer.open && self.explorer.focused {
            self.prompt_restore_sidebar = true;
        }
    }

    fn keep_external(&mut self, tab_id: TabId, stamp: Option<FileStamp>) {
        if let Some(stamp) = stamp
            && let Some(tab) = self.find_tab_mut(tab_id)
        {
            tab.kept = Some(stamp);
        }
        self.message = Some("Kept the editor text".to_string());
    }

    fn show_prompt(&mut self, tab_id: TabId, action: Pending) {
        self.focus_tab(tab_id);
        self.command_bar = None;
        self.explorer.blur();
        let name = file_label(self.find_tab(tab_id).and_then(|tab| tab.path.as_deref()));
        let (title, message, buttons) = match &action {
            Pending::Quit => (
                " Unsaved ".to_string(),
                format!("Save changes to {name} before quitting?"),
                confirm_buttons(),
            ),
            Pending::Close | Pending::CloseBatch(_) => (
                " Unsaved ".to_string(),
                format!("Save changes to {name} before closing?"),
                confirm_buttons(),
            ),
            Pending::Open(path) => (
                " Unsaved ".to_string(),
                format!(
                    "Save changes to {name} before opening {}?",
                    file_label(Some(path))
                ),
                confirm_buttons(),
            ),
            Pending::Workspace(path) => (
                " Unsaved ".to_string(),
                format!(
                    "Save changes to {name} before opening {}?",
                    file_label(Some(path))
                ),
                confirm_buttons(),
            ),
            Pending::Delete(_) => (
                " Delete ".to_string(),
                "Delete?".to_string(),
                confirm_buttons(),
            ),
            Pending::Reload { .. } => (
                " Changed ".to_string(),
                format!("{name} changed on disk. Reload it and discard unsaved edits?"),
                reload_buttons(),
            ),
        };
        self.prompt = Some(Prompt {
            title,
            message,
            buttons,
            selected: 0,
            action,
        });
    }

    fn handle_prompt(&mut self, action: PromptAction) {
        match action {
            PromptAction::Prev => self.move_prompt(-1),
            PromptAction::Next => self.move_prompt(1),
            PromptAction::Confirm => {
                let Some(index) = self.prompt.as_ref().map(|prompt| prompt.selected) else {
                    return;
                };
                self.activate_prompt(index);
            }
            PromptAction::Accelerator(letter) => {
                let Some(index) = self.prompt.as_ref().and_then(|prompt| {
                    prompt.buttons.iter().position(|button| {
                        button
                            .mnemonic
                            .is_some_and(|mnemonic| mnemonic.eq_ignore_ascii_case(&letter))
                    })
                }) else {
                    return;
                };
                self.activate_prompt(index);
            }
            PromptAction::Cancel => {
                let reload = self
                    .prompt
                    .as_ref()
                    .and_then(|prompt| match &prompt.action {
                        Pending::Reload { stamp, .. } => Some(*stamp),
                        _ => None,
                    });
                if let Some(stamp) = reload {
                    let tab_id = self.active_tab_id();
                    self.prompt = None;
                    self.keep_external(tab_id, stamp);
                    return;
                }
                let Some(index) = self.prompt.as_ref().and_then(|prompt| {
                    prompt
                        .buttons
                        .iter()
                        .position(|button| button.effect == ButtonEffect::Dismiss)
                }) else {
                    self.prompt = None;
                    self.restore_sidebar_focus();
                    return;
                };
                self.activate_prompt(index);
            }
        }
    }

    fn move_prompt(&mut self, delta: isize) {
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };
        let count = prompt.buttons.len() as isize;
        if count == 0 {
            return;
        }
        prompt.selected = (prompt.selected as isize + delta).rem_euclid(count) as usize;
    }

    fn activate_prompt(&mut self, index: usize) {
        let Some(prompt) = self.prompt.take() else {
            return;
        };
        let Some(effect) = prompt.buttons.get(index).map(|button| button.effect) else {
            self.prompt = Some(prompt);
            return;
        };
        let tab_id = self.active_tab_id();
        match effect {
            ButtonEffect::Dismiss => {
                let deleting = matches!(prompt.action, Pending::Delete(_));
                self.quit_skipped.clear();
                self.resume = None;
                self.restore_sidebar_focus();
                if deleting {
                    self.message = Some("Delete cancelled".to_string());
                }
            }
            ButtonEffect::Deny => match prompt.action {
                Pending::Quit => {
                    self.quit_skipped.push(tab_id);
                    self.continue_quit();
                }
                Pending::Close => {
                    if let Err(message) = self.close_active() {
                        self.message = Some(message);
                    } else {
                        self.restore_sidebar_focus();
                    }
                }
                Pending::CloseBatch(batch) => {
                    if let Err(message) = self.close_tab(tab_id) {
                        self.message = Some(message);
                        self.restore_sidebar_focus();
                    } else {
                        self.continue_close_batch(batch);
                    }
                }
                Pending::Open(path) => self.queue_load(self.active, tab_id, path),
                Pending::Workspace(path) => {
                    self.quit_skipped.push(tab_id);
                    self.continue_workspace(path);
                }
                Pending::Reload { stamp, .. } => self.keep_external(tab_id, stamp),
                Pending::Delete(_) => {
                    self.message = Some("Delete cancelled".to_string());
                    self.restore_sidebar_focus();
                }
            },
            ButtonEffect::Affirm => match prompt.action {
                Pending::Delete(paths) => self.queue_delete(paths),
                Pending::Reload { encoding, .. } => {
                    let encoding =
                        encoding.or_else(|| self.find_tab(tab_id).map(|tab| tab.encoding));
                    self.queue_reload(tab_id, encoding, None);
                }
                action => {
                    if let Err(message) = self.save_focused(None, Some(action)) {
                        self.message = Some(message);
                    }
                }
            },
        }
    }

    fn cancel_resume(&mut self) {
        if self.resume.take().is_some() {
            self.quit_skipped.clear();
            self.restore_sidebar_focus();
        }
    }

    fn restore_sidebar_focus(&mut self) {
        if self.prompt_restore_sidebar && self.explorer.open {
            self.explorer.focused = true;
        }
        self.prompt_restore_sidebar = false;
    }

    fn drop_reveal(&mut self, path: &Path) {
        if self
            .reveal_find
            .as_ref()
            .is_some_and(|(wanted, _)| same_path(wanted, path))
        {
            self.reveal_find = None;
        }
    }

    fn find_tab(&self, id: TabId) -> Option<&Tab> {
        self.editors
            .iter()
            .find_map(|editor| editor.tabs.iter().find(|tab| tab.id == id))
    }

    fn find_tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.editors
            .iter_mut()
            .find_map(|editor| editor.tabs.iter_mut().find(|tab| tab.id == id))
    }

    fn finish_save(
        &mut self,
        _pane: EditorId,
        tab_id: TabId,
        path: PathBuf,
        fingerprint: u64,
        epoch: u64,
        after: AfterSave,
        result: Result<FileStamp, String>,
    ) {
        if let Some(tab) = self.find_tab_mut(tab_id) {
            tab.saving = false;
        }
        let stamp = match result {
            Ok(stamp) => stamp,
            Err(message) => {
                self.message = Some(message);
                if let Some(action) = pending_from_after(after)
                    && self.find_tab(tab_id).is_some()
                {
                    self.show_prompt(tab_id, action);
                }
                return;
            }
        };

        let applied = self.find_tab(tab_id).is_some_and(|tab| tab.epoch == epoch);
        let keep_path = applied
            && (inside_workspace(&self.explorer.root, &path)
                || self.find_tab(tab_id).is_some_and(|tab| {
                    tab.path
                        .as_deref()
                        .is_some_and(|open| same_path(open, &path))
                }));
        if keep_path {
            let tab = self.find_tab_mut(tab_id).expect("tab exists");
            tab.path = Some(path.clone());
            tab.saved_fingerprint = fingerprint;
            tab.dirty = tab.buffer.fingerprint() != fingerprint;
            tab.disk = Some(stamp);
            tab.kept = None;
            tab.noted_missing = false;
            self.message = Some(format!("Saved {}", path.display()));
            self.notify_lsp_saved(tab_id);
        }
        self.queue_tree_scan(true);
        self.refresh_picker_index();

        if !applied {
            match after {
                AfterSave::Quit => self.continue_quit(),
                AfterSave::CloseBatch(batch) => self.continue_close_batch(batch),
                AfterSave::Workspace(path) => self.continue_workspace(path),
                AfterSave::Nothing | AfterSave::Close | AfterSave::Open(_) => {}
            }
            return;
        }

        let dirty = self.find_tab(tab_id).is_some_and(|tab| tab.dirty);
        match after {
            AfterSave::Nothing => {}
            AfterSave::Quit => self.continue_quit(),
            AfterSave::Close if dirty => self.show_prompt(tab_id, Pending::Close),
            AfterSave::Close => {
                if let Err(message) = self.close_tab(tab_id) {
                    self.message = Some(message);
                }
            }
            AfterSave::CloseBatch(batch) if dirty => {
                self.show_prompt(tab_id, Pending::CloseBatch(batch));
            }
            AfterSave::CloseBatch(batch) => {
                if let Err(message) = self.close_tab(tab_id) {
                    self.message = Some(message);
                    self.restore_sidebar_focus();
                } else {
                    self.continue_close_batch(batch);
                }
            }
            AfterSave::Open(path) if dirty => self.show_prompt(tab_id, Pending::Open(path)),
            AfterSave::Workspace(path) if dirty => {
                self.show_prompt(tab_id, Pending::Workspace(path))
            }
            AfterSave::Workspace(path) => self.continue_workspace(path),
            AfterSave::Open(path) => {
                if let Some(pane) = self.pane_of(tab_id) {
                    self.queue_load(pane, tab_id, path);
                }
            }
        }
    }

    fn pane_of(&self, tab_id: TabId) -> Option<EditorId> {
        self.editors
            .iter()
            .find(|editor| editor.tabs.iter().any(|tab| tab.id == tab_id))
            .map(|editor| editor.id)
    }

    fn close_tab(&mut self, tab_id: TabId) -> Result<(), String> {
        if !self.focus_tab(tab_id) {
            return Ok(());
        }
        self.close_active()
    }

    fn finish_load(
        &mut self,
        _pane: EditorId,
        tab_id: TabId,
        path: PathBuf,
        generation: u64,
        kind: LoadKind,
        result: Result<Decoded, OpenError>,
    ) {
        let baseline = {
            let Some(tab) = self.find_tab(tab_id) else {
                return;
            };
            if tab.load_generation != generation {
                return;
            }
            tab.load_baseline
        };
        if let Some(tab) = self.find_tab_mut(tab_id) {
            tab.loading = false;
        }
        let failure = result
            .as_ref()
            .err()
            .map(|error| error.clone().message(&path));
        self.finish_load_inner(tab_id, path, kind, result, baseline);
        self.agent_tab_loaded(tab_id, failure);
    }

    fn finish_load_inner(
        &mut self,
        tab_id: TabId,
        path: PathBuf,
        kind: LoadKind,
        result: Result<Decoded, OpenError>,
        baseline: u64,
    ) {
        let reloading = matches!(kind, LoadKind::Reload { .. });
        let place = match &kind {
            LoadKind::Reload { line, col, .. } => Some((*line, *col)),
            LoadKind::Open { place, .. } => *place,
        };
        let focus_editor = matches!(kind, LoadKind::Open { focus: true, .. });
        match result {
            Ok(decoded) => {
                let unchanged = self
                    .find_tab(tab_id)
                    .is_some_and(|tab| tab.buffer.fingerprint() == baseline);
                if !unchanged {
                    self.message = Some(if reloading {
                        "Reload cancelled because the buffer changed".to_string()
                    } else {
                        "Open cancelled because the buffer changed".to_string()
                    });
                    self.prompt_restore_sidebar = false;
                    self.drop_reveal(&path);
                    self.drop_pending_place(&path);
                    return;
                }
                let same = self
                    .find_tab(tab_id)
                    .is_some_and(|tab| tab.buffer.rope().to_string() == decoded.text);
                if reloading && same {
                    let tab = self.find_tab_mut(tab_id).expect("tab exists");
                    tab.encoding = decoded.encoding;
                    tab.disk = Some(decoded.stamp);
                    tab.saved_fingerprint = tab.buffer.fingerprint();
                    tab.dirty = false;
                    tab.readable = true;
                    tab.kept = None;
                    tab.noted_missing = false;
                    tab.path = Some(path);
                    self.message = None;
                    return;
                }
                let mut buffer = self.style_buffer(Buffer::from_text(&decoded.text));
                if let Some((line, col)) = place {
                    buffer.place_cursor(line, col);
                }
                let (scroll_line, scroll_col) = buffer.cursor_line_col();
                let saved_fingerprint = buffer.fingerprint();
                let tab = self.find_tab_mut(tab_id).expect("tab exists");
                let width = tab.view.width;
                let height = tab.view.height;
                tab.buffer = buffer;
                tab.path = Some(path.clone());
                tab.saved_fingerprint = saved_fingerprint;
                tab.dirty = false;
                tab.epoch = tab.epoch.wrapping_add(1);
                tab.encoding = decoded.encoding;
                tab.disk = Some(decoded.stamp);
                tab.kept = None;
                tab.readable = true;
                tab.noted_missing = false;
                tab.lsp_edits.clear();
                if reloading {
                    tab.view.scroll_to(scroll_line, scroll_col);
                    self.reset_syntax(tab_id);
                    self.request_diff(tab_id);
                    self.message = Some(format!("Reloaded {}", path.display()));
                    return;
                }
                tab.view.resize(width as u16, height as u16);
                if place.is_some() {
                    tab.view.scroll_to(scroll_line, scroll_col);
                } else {
                    tab.view.scroll_x = 0;
                    tab.view.scroll_y = 0;
                }
                self.reset_syntax(tab_id);
                self.request_diff(tab_id);
                if focus_editor {
                    self.focus_tab(tab_id);
                    self.explorer.blur();
                    self.end_file_mode();
                }
                self.prompt_restore_sidebar = false;
                self.message = None;
                if self
                    .reveal_find
                    .as_ref()
                    .is_some_and(|(wanted, _)| same_path(wanted, &path))
                {
                    let query = self.reveal_find.take().map(|(_, query)| query);
                    if let Some(query) = query {
                        self.open_find_mode(&query);
                    }
                }
                self.apply_pending_place(&path);
            }
            Err(error) => {
                self.drop_reveal(&path);
                self.drop_pending_place(&path);
                if let LoadKind::Reload { noticed, .. } = kind {
                    self.message = Some(error.message(&path));
                    if let Some(stamp) = noticed
                        && let Some(tab) = self.find_tab_mut(tab_id)
                    {
                        tab.disk = Some(stamp);
                        tab.kept = None;
                    }
                    return;
                }
                let undecoded = matches!(error, OpenError::Undecoded(_));
                self.message = Some(error.message(&path));
                if undecoded {
                    if let Some(tab) = self.find_tab_mut(tab_id) {
                        tab.path = Some(path);
                        tab.readable = false;
                        tab.disk = None;
                    }
                    self.focus_tab(tab_id);
                    self.explorer.blur();
                    self.end_file_mode();
                    self.prompt_restore_sidebar = false;
                    return;
                }
                let unused = self.find_tab(tab_id).is_some_and(|tab| {
                    tab.path.is_none() && !tab.dirty && tab.buffer.rope().len_chars() == 0
                });
                let extra = self
                    .pane_of(tab_id)
                    .is_some_and(|pane| self.editor(pane).tabs.len() > 1);
                if unused && extra {
                    let _ = self.close_tab(tab_id);
                }
                self.restore_sidebar_focus();
            }
        }
    }

    fn finish_stat(
        &mut self,
        tab_id: TabId,
        path: PathBuf,
        known: FileStamp,
        result: Result<FileStamp, String>,
    ) {
        enum Seen {
            Ignore,
            Missing(String),
            Same,
            Changed {
                dirty: bool,
                kept: bool,
                stamp: FileStamp,
                encoding: TextEncoding,
            },
        }
        let seen = {
            let Some(tab) = self.find_tab_mut(tab_id) else {
                return;
            };
            tab.stat_pending = false;
            if tab.path.as_ref() != Some(&path)
                || tab.disk != Some(known)
                || tab.loading
                || tab.saving
            {
                Seen::Ignore
            } else {
                match result {
                    Err(message) => {
                        if tab.noted_missing {
                            Seen::Ignore
                        } else {
                            tab.noted_missing = true;
                            Seen::Missing(message)
                        }
                    }
                    Ok(stamp) if stamp == known => {
                        tab.noted_missing = false;
                        Seen::Same
                    }
                    Ok(stamp) => {
                        tab.noted_missing = false;
                        Seen::Changed {
                            dirty: tab.dirty,
                            kept: tab.kept == Some(stamp),
                            encoding: tab.encoding,
                            stamp,
                        }
                    }
                }
            }
        };
        match seen {
            Seen::Ignore | Seen::Same => {}
            Seen::Missing(message) => self.message = Some(message),
            Seen::Changed {
                dirty: true,
                kept: false,
                stamp,
                ..
            } if self.prompt.is_none() => self.show_prompt(
                tab_id,
                Pending::Reload {
                    encoding: None,
                    stamp: Some(stamp),
                },
            ),
            Seen::Changed {
                dirty: false,
                stamp,
                encoding,
                ..
            } if self.prompt.is_none() => {
                self.queue_reload(tab_id, Some(encoding), Some(stamp));
            }
            Seen::Changed { .. } => {}
        }
    }

    pub fn scroll_to_cursor(&mut self) {
        let tab = self.active_editor_mut().tab_mut();
        let (line, col) = tab.buffer.cursor_line_col();
        tab.view.scroll_to(line, col);
    }

    /// Moves the cursor and the viewport together so the cursor keeps its screen row.
    fn page(&mut self, down: bool, extend: bool) {
        let lines = self.view().height.max(1);
        if down {
            let last_line = self.buffer().len_lines() - 1;
            self.buffer_mut()
                .move_cursor(Movement::PageDown(lines), extend);
            let scroll_y = (self.view().scroll_y + lines).min(last_line);
            self.view_mut().scroll_y = scroll_y;
        } else {
            self.buffer_mut()
                .move_cursor(Movement::PageUp(lines), extend);
            let scroll_y = self.view().scroll_y.saturating_sub(lines);
            self.view_mut().scroll_y = scroll_y;
        }
    }
}

/// PANE mode state: where focus was, and the window the arrows have reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneSelect {
    pub origin: Surface,
    pub candidate: Surface,
}

fn delete_message(explorer: &Explorer, rels: &[PathBuf]) -> String {
    if rels.len() == 1 {
        let path = &rels[0];
        let is_dir = explorer
            .entries()
            .iter()
            .any(|entry| entry.path == *path && entry.is_dir);
        if is_dir {
            format!("Delete {} and everything inside?", path.display())
        } else {
            format!("Delete {}?", path.display())
        }
    } else {
        format!("Delete {} items?", rels.len())
    }
}

fn diff_message(result: &DiffResult) -> String {
    match result {
        DiffResult::Diff(diff) if diff.is_empty() => "No changes".to_string(),
        DiffResult::Diff(_) => "Diff on".to_string(),
        DiffResult::NotARepository => "Not a git repository".to_string(),
        DiffResult::GitMissing => "git was not found".to_string(),
        DiffResult::Binary => "Binary file".to_string(),
        DiffResult::Failed(message) => message.clone(),
    }
}

fn single_name(arg: &str) -> Result<&str, String> {
    let name = arg.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\'])
        || name.chars().any(|c| c.is_control())
    {
        return Err("Enter a file name with no folders".to_string());
    }
    Ok(name)
}

/// Workspace-relative target of `new-file` / `new-folder`. `base` is the folder a
/// relative path starts from. A leading `/` or `\` starts at the workspace root.
/// `/` and `\` both separate folders; `.` is skipped and `..` climbs, but never above
/// the workspace.
fn new_entry_rel(base: &Path, arg: &str, dir: bool) -> Result<PathBuf, String> {
    let arg = arg.trim();
    if arg.is_empty() {
        return Err("Enter a path".to_string());
    }
    if arg.chars().any(char::is_control) {
        return Err("That name has a control character".to_string());
    }
    if !dir && arg.ends_with(['/', '\\']) {
        return Err("Enter a file name after the last /".to_string());
    }
    let mut parts: Vec<String> = if arg.starts_with(['/', '\\']) {
        Vec::new()
    } else {
        base.components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    for part in arg.split(['/', '\\']) {
        match part.trim() {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err("That path is outside the workspace".to_string());
                }
            }
            _ => parts.push(part.to_string()),
        }
    }
    if parts.is_empty() {
        return Err("That path is the workspace itself".to_string());
    }
    Ok(parts.iter().collect())
}

fn abs_in(root: &Path, rel: &Path) -> Result<PathBuf, String> {
    std::path::absolute(root.join(rel))
        .map_err(|err| format!("Cannot resolve {}: {err}", rel.display()))
}

fn ensure_inside(root: &Path, path: &Path, allow_root: bool) -> Result<PathBuf, String> {
    let root =
        std::path::absolute(root).map_err(|err| format!("Cannot resolve the workspace: {err}"))?;
    let path = std::path::absolute(path)
        .map_err(|err| format!("Cannot resolve {}: {err}", path.display()))?;
    if crate::session::same_directory(&root, &path) {
        if allow_root {
            return Ok(path);
        }
        return Err("That path is the workspace itself".to_string());
    }
    if crate::services::tree::relative_from(&root, &path).is_none() {
        return Err("That path is outside the workspace".to_string());
    }
    Ok(path)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

/// `~` and `~/rest` expand to the home folder. Every other path is left as typed.
fn expand_user(arg: &str) -> Result<PathBuf, String> {
    if arg == "~" {
        return home_dir().ok_or_else(|| "No home folder".to_string());
    }
    if let Some(rest) = arg.strip_prefix("~/").or_else(|| arg.strip_prefix("~\\")) {
        let home = home_dir().ok_or_else(|| "No home folder".to_string())?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(arg))
}

/// A folder to open. Absolute paths, `~`, and paths relative to `current` are accepted.
fn resolve_workspace(current: &Path, arg: &str) -> Result<PathBuf, String> {
    let arg = arg.trim();
    if arg.is_empty() {
        return Err("Enter a folder".to_string());
    }
    let raw = expand_user(arg)?;
    let joined = if raw.is_absolute() {
        raw
    } else {
        current.join(raw)
    };
    let path = std::path::absolute(&joined)
        .map_err(|err| format!("Cannot resolve {}: {err}", joined.display()))?;
    if !path.is_dir() {
        return Err(format!("Not a folder: {}", path.display()));
    }
    Ok(path)
}

fn resolve_in_workspace(root: &Path, arg: &str) -> Result<PathBuf, String> {
    let arg = arg.trim();
    if arg.is_empty() {
        return Err("Enter a folder".to_string());
    }
    let raw = PathBuf::from(arg);
    let joined = if raw.is_absolute() {
        raw
    } else {
        root.join(raw)
    };
    ensure_inside(root, &joined, true)
}

fn first_leaf(layout: &Layout) -> EditorId {
    match layout {
        Layout::Leaf(id) => *id,
        Layout::Split { first, .. } => first_leaf(first),
    }
}

fn relative_to(root: &Path, path: &Path) -> Option<PathBuf> {
    let root = std::path::absolute(root).ok()?;
    let path = std::path::absolute(path).ok()?;
    crate::services::tree::relative_from(&root, &path)
}

fn covers(parent: &Path, child: &Path) -> bool {
    inside_workspace(parent, child)
}

fn retarget_path(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let path = std::path::absolute(path).ok()?;
    let from = std::path::absolute(from).ok()?;
    let to = std::path::absolute(to).ok()?;
    if crate::session::same_directory(&path, &from) {
        return Some(to);
    }
    crate::services::tree::relative_from(&from, &path).map(|rel| to.join(rel))
}

fn pending_after(action: Pending) -> AfterSave {
    match action {
        Pending::Quit => AfterSave::Quit,
        Pending::Close => AfterSave::Close,
        Pending::CloseBatch(batch) => AfterSave::CloseBatch(batch),
        Pending::Open(path) => AfterSave::Open(path),
        Pending::Workspace(path) => AfterSave::Workspace(path),
        Pending::Delete(_) | Pending::Reload { .. } => AfterSave::Nothing,
    }
}

fn pending_from_after(after: AfterSave) -> Option<Pending> {
    match after {
        AfterSave::Nothing => None,
        AfterSave::Quit => Some(Pending::Quit),
        AfterSave::Close => Some(Pending::Close),
        AfterSave::CloseBatch(batch) => Some(Pending::CloseBatch(batch)),
        AfterSave::Open(path) => Some(Pending::Open(path)),
        AfterSave::Workspace(path) => Some(Pending::Workspace(path)),
    }
}

fn display_rel(path: &Path) -> String {
    let mut out = String::new();
    for (index, component) in path.components().enumerate() {
        if index > 0 {
            out.push('/');
        }
        out.push_str(&component.as_os_str().to_string_lossy());
    }
    out
}

fn file_label(path: Option<&Path>) -> String {
    path.and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "[No Name]".to_string())
}

/// `path` joined onto the open folder when it is relative. An absolute path is kept.
/// A relative path that climbs out of `root` is an error, so a save stays in that folder.
fn locate(root: &Path, path: PathBuf) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return std::path::absolute(&path)
            .map_err(|err| format!("Cannot resolve {}: {err}", path.display()));
    }
    ensure_inside(root, &root.join(path), false)
}

/// True when `path` is `root` or a file inside it. Windows ignores case.
fn inside_workspace(root: &Path, path: &Path) -> bool {
    let (Ok(root), Ok(path)) = (std::path::absolute(root), std::path::absolute(path)) else {
        return false;
    };
    crate::session::same_directory(&root, &path)
        || crate::services::tree::relative_from(&root, &path).is_some()
}

/// `a.md` → `A.md` in the same folder. On a case-insensitive disk the target
/// "exists" because it is the same file, so this is not a clash.
fn case_only_rename(from: &Path, to: &Path) -> bool {
    from.parent() == to.parent()
        && match (from.file_name(), to.file_name()) {
            (Some(a), Some(b)) => {
                a != b && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
            }
            _ => false,
        }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::path::absolute(a), std::path::absolute(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered_lines(count: usize) -> Buffer {
        let lines: Vec<String> = (0..count).map(|i| i.to_string()).collect();
        Buffer::from_text(&lines.join("\n"))
    }

    /// `text` with `|` at the cursor, opened as `path` and parsed when `parse` is set.
    fn quotes_app(text: &str, path: Option<&str>, parse: bool) -> App {
        let at = text.chars().position(|ch| ch == '|').unwrap();
        let mut app = App::new(
            Buffer::from_text(&text.replacen('|', "", 1)),
            path.map(Into::into),
        );
        if parse {
            for job in app.take_jobs() {
                app.handle_event(crate::jobs::run(job));
            }
            assert!(
                app.active_editor()
                    .tab()
                    .syntax
                    .as_ref()
                    .unwrap()
                    .has_tree()
            );
        }
        app.buffer_mut().move_to(at, false);
        app
    }

    fn select_quotes(app: &mut App) -> String {
        app.run_command(crate::command::CommandId::SelectInsideQuotes, None)
            .unwrap();
        let selection = app.buffer().selection();
        let (start, end) = (
            selection.anchor.min(selection.head),
            selection.anchor.max(selection.head),
        );
        app.buffer().rope().slice(start..end).to_string()
    }

    #[test]
    fn select_inside_quotes_takes_the_string_then_its_quotes() {
        for parse in [false, true] {
            let mut app = quotes_app(
                "fn main() {\n    println!(\"Hello,| world!\");\n}\n",
                Some("src/main.rs"),
                parse,
            );
            assert_eq!(select_quotes(&mut app), "Hello, world!");
            assert_eq!(select_quotes(&mut app), "\"Hello, world!\"");
            assert_eq!(select_quotes(&mut app), "Hello, world!");
        }
    }

    #[test]
    fn select_inside_quotes_ignores_rust_lifetimes_and_reads_char_literals() {
        // A line scan would pair the two lifetime marks and select `a>(x: &`.
        let text = "fn f<'a>(x|: &'a str) -> char { 'x' }";
        let mut app = quotes_app(text, Some("src/lib.rs"), true);
        assert_eq!(select_quotes(&mut app), "");
        assert!(app.buffer().selection().is_empty());

        let mut app = quotes_app(
            "fn f<'a>(x: &'|a str) -> char { 'x' }",
            Some("src/lib.rs"),
            true,
        );
        select_quotes(&mut app);
        assert!(app.buffer().selection().is_empty());

        let mut app = quotes_app(
            "fn f<'a>(x: &'a str) -> char { '|x' }",
            Some("src/lib.rs"),
            true,
        );
        assert_eq!(select_quotes(&mut app), "x");
        let mut app = quotes_app(
            "let q = '|\"'; let s = \"a\\\"b\";",
            Some("src/lib.rs"),
            true,
        );
        assert_eq!(select_quotes(&mut app), "\"");
        let mut app = quotes_app(
            "let q = '\"'; let s = \"a\\\"|b\";",
            Some("src/lib.rs"),
            true,
        );
        assert_eq!(select_quotes(&mut app), "a\\\"b");
    }

    #[test]
    fn select_inside_quotes_uses_the_tree_across_lines_and_scans_plain_text() {
        let mut app = quotes_app("x = \"\"\"first\nsec|ond\"\"\"\n", Some("a.py"), true);
        assert_eq!(select_quotes(&mut app), "first\nsecond");

        let mut app = quotes_app("say `hi| there` and 'bye'", None, false);
        assert_eq!(select_quotes(&mut app), "hi there");
        let mut app = quotes_app("no quotes| here", None, false);
        assert_eq!(select_quotes(&mut app), "");
        assert_eq!(app.buffer().selection().head, 9);
    }

    fn select_pair(app: &mut App, id: crate::command::CommandId) -> String {
        app.run_command(id, None).unwrap();
        let selection = app.buffer().selection();
        let (start, end) = (
            selection.anchor.min(selection.head),
            selection.anchor.max(selection.head),
        );
        app.buffer().rope().slice(start..end).to_string()
    }

    #[test]
    fn select_inside_pair_takes_nested_and_multi_line_pairs_then_their_brackets() {
        use crate::command::CommandId::{
            SelectInsideBraces, SelectInsideBrackets, SelectInsideParens,
        };
        let text = "fn main() {\n    let t = add(first(1|, 2), [3, 4]);\n}\n";
        for parse in [false, true] {
            let mut app = quotes_app(text, Some("src/main.rs"), parse);
            assert_eq!(select_pair(&mut app, SelectInsideParens), "1, 2");
            assert_eq!(select_pair(&mut app, SelectInsideParens), "(1, 2)");
            assert_eq!(select_pair(&mut app, SelectInsideParens), "1, 2");

            let mut app = quotes_app(text, Some("src/main.rs"), parse);
            assert_eq!(
                select_pair(&mut app, SelectInsideBraces),
                "\n    let t = add(first(1, 2), [3, 4]);\n"
            );
            assert_eq!(
                select_pair(&mut app, SelectInsideBraces),
                "{\n    let t = add(first(1, 2), [3, 4]);\n}"
            );

            let mut app = quotes_app(text, Some("src/main.rs"), parse);
            select_pair(&mut app, SelectInsideBrackets);
            assert!(
                app.buffer().selection().is_empty(),
                "no [] around the cursor"
            );
        }
        let mut app = quotes_app("x = [1, |[2, 3]]", None, false);
        assert_eq!(select_pair(&mut app, SelectInsideBrackets), "2, 3");
        let mut app = quotes_app("x = [1, [2, 3|]]", None, false);
        assert_eq!(select_pair(&mut app, SelectInsideBrackets), "2, 3");
        let mut app = quotes_app("x = [1, [2, 3]|]", None, false);
        assert_eq!(select_pair(&mut app, SelectInsideBrackets), "1, [2, 3]");
    }

    #[test]
    fn select_inside_pair_skips_brackets_in_strings_and_comments_with_a_tree() {
        use crate::command::CommandId::SelectInsideParens;
        let text = "fn f() { g(\")\", x|); // )\n}\n";
        let mut app = quotes_app(text, Some("src/lib.rs"), true);
        assert_eq!(select_pair(&mut app, SelectInsideParens), "\")\", x");

        // Inside a string its own brackets pair first, then the code around it.
        let mut app = quotes_app("fn f() { g(\"(a|b)\"); }", Some("src/lib.rs"), true);
        assert_eq!(select_pair(&mut app, SelectInsideParens), "ab");
        let mut app = quotes_app("fn f() { g(\"a|b\"); }", Some("src/lib.rs"), true);
        assert_eq!(select_pair(&mut app, SelectInsideParens), "\"ab\"");
    }

    #[test]
    fn select_inside_pair_without_a_pair_keeps_the_cursor() {
        use crate::command::CommandId::SelectInsideBraces;
        let mut app = quotes_app("let x| = (1, 2);", None, false);
        assert_eq!(select_pair(&mut app, SelectInsideBraces), "");
        assert_eq!(app.buffer().selection().head, 5);
    }

    #[test]
    fn select_inside_picks_the_nearest_pair_and_expands_along_the_nest() {
        use crate::command::CommandId::SelectInside;
        let mut app = quotes_app("{[(x|)]}", None, false);
        assert_eq!(select_pair(&mut app, SelectInside), "x");
        assert_eq!(select_pair(&mut app, SelectInside), "(x)");
        assert_eq!(select_pair(&mut app, SelectInside), "[(x)]");
        // Wrap shrinks back to the innermost.
        assert_eq!(select_pair(&mut app, SelectInside), "x");
        // Backticks count; angle brackets in a comparison do not.
        let mut app = quotes_app("run `cargo |test` now", None, false);
        assert_eq!(select_pair(&mut app, SelectInside), "cargo test");
        let mut app = quotes_app("if a < b && c > |d { }", None, false);
        assert_eq!(select_pair(&mut app, SelectInside), "");
        assert_eq!(app.message.as_deref(), Some("No enclosing pair"));
        assert_eq!(app.buffer().selection().head, 16);
        // Cursor on a delimiter uses that pair.
        let mut app = quotes_app("f(|)", None, false);
        assert_eq!(select_pair(&mut app, SelectInside), "");
        assert_eq!(
            (
                app.buffer().selection().anchor,
                app.buffer().selection().head
            ),
            (2, 2)
        );
        // Mixed quote and bracket nesting, either way around.
        let mut app = quotes_app(r#"("a [|b] c")"#, None, false);
        assert_eq!(select_pair(&mut app, SelectInside), "b");
        assert_eq!(select_pair(&mut app, SelectInside), "a [b] c");
        assert_eq!(select_pair(&mut app, SelectInside), "\"a [b] c\"");
        // Multi-line brackets.
        let mut app = quotes_app("fn f() {\n    if x {\n        y|;\n    }\n}\n", None, false);
        assert_eq!(select_pair(&mut app, SelectInside), "\n        y;\n    ");
    }

    #[test]
    fn select_inside_arrows_walk_the_nest_without_wrapping() {
        use crate::command::CommandId::{SelectInside, SelectInsideInner, SelectInsideOuter};
        let mut app = quotes_app("{[(x|)]}", None, false);
        assert_eq!(select_pair(&mut app, SelectInside), "x");
        assert!(app.modal_state.nest.is_some());
        assert_eq!(select_pair(&mut app, SelectInsideOuter), "(x)");
        assert_eq!(select_pair(&mut app, SelectInsideOuter), "[(x)]");
        // Outermost: Right is a no-op and the nest stays.
        assert_eq!(select_pair(&mut app, SelectInsideOuter), "[(x)]");
        assert_eq!(select_pair(&mut app, SelectInsideInner), "(x)");
        assert_eq!(select_pair(&mut app, SelectInsideInner), "x");
        // Innermost: Left is a no-op.
        assert_eq!(select_pair(&mut app, SelectInsideInner), "x");
        assert!(app.modal_state.nest.is_some());
        // Command Bar names start a nest even without a prior `si` session.
        let mut app = quotes_app("{[(x|)]}", None, false);
        assert_eq!(select_pair(&mut app, SelectInsideOuter), "x");
        assert_eq!(select_pair(&mut app, SelectInsideOuter), "(x)");
        assert_eq!(select_pair(&mut app, SelectInsideInner), "x");
        let mut app = quotes_app("let x| = 1;", None, false);
        assert_eq!(select_pair(&mut app, SelectInsideOuter), "");
        assert_eq!(app.message.as_deref(), Some("No enclosing pair"));
        assert!(app.modal_state.nest.is_none());
    }

    #[test]
    fn select_inside_left_descends_into_a_child_inside_the_selection() {
        use crate::command::CommandId::{SelectInside, SelectInsideInner, SelectInsideOuter};
        let on_brace = concat!(
            "fn main() |{\n",
            "    let items = [1, 2, 3];\n",
            "    if items.len() > 0 {\n",
            "        println!(\"{}\", items[0]);\n",
            "    }\n",
            "}",
        );
        for parse in [false, true] {
            let mut app = quotes_app(on_brace, Some("src/main.rs"), parse);
            let body = select_pair(&mut app, SelectInside);
            assert!(
                body.contains("let items = [1, 2, 3];"),
                "{body:?} parse={parse}"
            );
            assert!(body.contains("if items.len()"), "{body:?}");
            // First top-level child is the array, not the later `if`.
            assert_eq!(select_pair(&mut app, SelectInsideInner), "1, 2, 3");
            // No pair inside the numbers: Left stays put.
            assert_eq!(select_pair(&mut app, SelectInsideInner), "1, 2, 3");
            // Right climbs back to the main body, then Left descends again.
            assert_eq!(select_pair(&mut app, SelectInsideOuter), body);
            assert_eq!(select_pair(&mut app, SelectInsideInner), "1, 2, 3");
        }

        // After expanding out of the `if`, Left prefers the child that held the cursor.
        let in_if = concat!(
            "fn main() {\n",
            "    let items = [1, 2, 3];\n",
            "    if items.len() > 0 {\n",
            "        |println!(\"{}\", items[0]);\n",
            "    }\n",
            "}",
        );
        let mut app = quotes_app(in_if, Some("src/main.rs"), false);
        let if_body = select_pair(&mut app, SelectInside);
        assert!(if_body.contains("println!"), "{if_body:?}");
        assert!(!if_body.contains("let items"), "{if_body:?}");
        let main = select_pair(&mut app, SelectInsideOuter);
        assert!(main.contains("let items"), "{main:?}");
        assert_eq!(select_pair(&mut app, SelectInsideInner), if_body);
    }

    #[test]
    fn command_bar_aliases_run_the_inside_commands() {
        let mut app = quotes_app(
            "fn main() {\n    println!(\"Hello,| world!\");\n}\n",
            Some("src/main.rs"),
            false,
        );
        run(&mut app, "\"\"");
        assert_eq!(app.buffer().selected_text(), "Hello, world!");
        run(&mut app, "''");
        assert_eq!(app.buffer().selected_text(), "\"Hello, world!\"");
        // The parentheses hold exactly that selection, so `()` takes them in too.
        run(&mut app, "()");
        assert_eq!(app.buffer().selected_text(), "(\"Hello, world!\")");
        run(&mut app, "{}");
        assert_eq!(
            app.buffer().selected_text(),
            "\n    println!(\"Hello, world!\");\n"
        );
    }

    #[test]
    fn ctrl_shift_quote_selects_inside_quotes_in_the_editor() {
        let mut app = quotes_app("say(\"hi| there\")", None, false);
        app.handle(SemanticAction::SelectInsideQuotes);
        assert_eq!(app.buffer().selected_text(), "hi there");
    }

    fn shown(app: &App) -> String {
        let mut text = app.buffer().rope().to_string();
        let head = app.buffer().selection().head;
        let byte = app.buffer().rope().char_to_byte(head);
        text.insert(byte, '|');
        text
    }

    #[test]
    fn enter_between_braces_splits_and_undoes_in_one_step() {
        let mut app = quotes_app("fn main() {|}", Some("src/main.rs"), true);
        app.handle(SemanticAction::InsertNewline);
        assert_eq!(shown(&app), "fn main() {\n    |\n}");
        app.handle(SemanticAction::InsertChar('x'));
        assert_eq!(shown(&app), "fn main() {\n    x|\n}");
        app.handle(SemanticAction::Undo);
        app.handle(SemanticAction::Undo);
        assert_eq!(shown(&app), "fn main() {|}");
    }

    #[test]
    fn enter_ignores_an_opener_inside_a_string_with_a_tree() {
        let mut app = quotes_app("fn f() {\n    let s = \"{|\";\n}", Some("src/lib.rs"), true);
        app.handle(SemanticAction::InsertNewline);
        assert_eq!(shown(&app), "fn f() {\n    let s = \"{\n    |\";\n}");
    }

    #[test]
    fn enter_after_a_python_block_opener_and_typed_closer_dedents() {
        let mut app = quotes_app("def f():|", Some("a.py"), false);
        app.handle(SemanticAction::InsertNewline);
        assert_eq!(shown(&app), "def f():\n    |");

        let mut app = quotes_app("const a = {\n  b: 1,|", Some("a.js"), false);
        app.buffer_mut().apply_editor_style(true, 2, None);
        app.handle(SemanticAction::InsertNewline);
        assert_eq!(shown(&app), "const a = {\n  b: 1,\n  |");
        app.handle(SemanticAction::InsertChar('}'));
        assert_eq!(shown(&app), "const a = {\n  b: 1,\n}|");
        app.handle(SemanticAction::Undo);
        assert_eq!(shown(&app), "const a = {\n  b: 1,\n  |");
    }

    #[test]
    fn auto_indent_off_keeps_the_plain_line_indent() {
        let mut app = quotes_app("    fn main() {|}", Some("src/main.rs"), false);
        app.editor_prefs.auto_indent = false;
        app.handle(SemanticAction::InsertNewline);
        assert_eq!(shown(&app), "    fn main() {\n    |}");
        app.handle(SemanticAction::InsertChar('}'));
        assert_eq!(shown(&app), "    fn main() {\n    }|}");
    }

    #[test]
    fn match_bracket_moves_the_cursor_and_shift_keeps_the_anchor() {
        let mut app = App::new(Buffer::from_text("f(a)"), None);
        app.buffer_mut().move_to(1, false);
        app.handle(SemanticAction::MatchBracket { extend: false });
        assert_eq!(app.buffer().selection().head, 3);
        app.handle(SemanticAction::MatchBracket { extend: false });
        assert_eq!(app.buffer().selection().head, 1);
        assert!(app.buffer().selection().is_empty());

        app.handle(SemanticAction::MatchBracket { extend: true });
        assert_eq!(
            app.buffer().selection(),
            crate::buffer::Selection { anchor: 1, head: 3 }
        );

        app.buffer_mut().move_to(0, false);
        app.handle(SemanticAction::MatchBracket { extend: false });
        assert_eq!(app.buffer().selection().head, 0);

        app.buffer_mut().move_to(1, false);
        app.run_command(crate::command::CommandId::MatchBracket, None)
            .unwrap();
        assert_eq!(app.buffer().selection().head, 3);
    }

    #[test]
    fn scrolling_keeps_scrolloff_margin() {
        let mut app = App::new(numbered_lines(100), None);
        app.view_mut().resize(80, 10);
        for _ in 0..50 {
            app.handle(SemanticAction::Move {
                movement: Movement::Down,
                extend: false,
            });
        }
        app.scroll_to_cursor();
        assert_eq!(app.view().scroll_y, 50 + SCROLLOFF + 1 - 10);
    }

    #[test]
    fn page_down_moves_by_viewport_height() {
        let mut app = App::new(numbered_lines(100), None);
        app.view_mut().resize(80, 20);
        app.handle(SemanticAction::PageDown { extend: false });
        assert_eq!(app.buffer().cursor_line_col().0, 20);
        assert_eq!(app.view().scroll_y, 20);

        app.handle(SemanticAction::PageUp { extend: true });
        assert_eq!(app.buffer().cursor_line_col().0, 0);
        assert_eq!(
            app.buffer().selection().anchor,
            app.buffer().rope().line_to_char(20)
        );
    }

    fn bar(app: &mut App, action: CommandBarAction) {
        app.handle(SemanticAction::CommandBar(action));
    }

    fn type_in_bar(app: &mut App, text: &str) {
        bar(app, CommandBarAction::Insert(text.into()));
    }

    #[test]
    fn goto_completes_argument_then_runs_and_becomes_recent() {
        let mut app = App::new(numbered_lines(10), None);
        app.handle(SemanticAction::OpenCommandBar);
        assert_eq!(app.focus(), Focus::CommandBar);

        type_in_bar(&mut app, "go");
        bar(&mut app, CommandBarAction::Submit);
        assert_eq!(app.command_bar.as_ref().unwrap().input, "goto ");

        type_in_bar(&mut app, "5");
        bar(&mut app, CommandBarAction::Submit);
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.buffer().cursor_line_col(), (4, 0));
        assert_eq!(app.recent_command, Some(CommandId::GotoLine));
    }

    #[test]
    fn diff_runs_off_the_ui_thread_and_follows_an_edit() {
        use crate::services::git::{DiffResult, LineKind, diff_lines};

        let mut app = App::new(Buffer::from_text("one\n"), Some("a.rs".into()));
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "diff");
        bar(&mut app, CommandBarAction::Submit);
        assert!(app.show_diff());
        assert_eq!(app.message.as_deref(), Some("Diff on"));

        let queued: Vec<_> = app
            .take_jobs()
            .into_iter()
            .filter(|job| matches!(job, Job::GitDiff { .. }))
            .collect();
        assert_eq!(queued.len(), 1);
        let Job::GitDiff {
            tab_id,
            path,
            generation,
            fingerprint,
            ..
        } = queued.into_iter().next().unwrap()
        else {
            unreachable!("filtered");
        };

        app.handle(SemanticAction::InsertChar('x'));
        assert!(
            !app.take_jobs()
                .into_iter()
                .any(|job| matches!(job, Job::GitDiff { .. }))
        );

        app.handle_event(AppEvent::GitDiff {
            tab_id,
            path: path.clone(),
            generation,
            fingerprint,
            result: DiffResult::Diff(diff_lines(&[], &["one".into()])),
        });
        assert!(app.buffer().line_content(0).starts_with('x'));
        assert!(app.editor(app.active_id()).tab().file_diff().is_none());

        let follow: Vec<_> = app
            .take_jobs()
            .into_iter()
            .filter(|job| matches!(job, Job::GitDiff { .. }))
            .collect();
        assert_eq!(follow.len(), 1);
        let Job::GitDiff {
            tab_id,
            path,
            generation,
            fingerprint,
            ..
        } = follow.into_iter().next().unwrap()
        else {
            unreachable!("filtered");
        };
        let diff = diff_lines(&["one".into()], &["xone".into()]);
        assert_eq!(diff.kind(0), Some(LineKind::Modified));
        app.handle_event(AppEvent::GitDiff {
            tab_id,
            path,
            generation,
            fingerprint,
            result: DiffResult::Diff(diff),
        });
        assert_eq!(
            app.editor(app.active_id())
                .tab()
                .file_diff()
                .unwrap()
                .kind(0),
            Some(LineKind::Modified)
        );
    }

    #[test]
    fn diff_without_a_path_does_not_call_git() {
        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "diff");
        bar(&mut app, CommandBarAction::Submit);
        assert!(app.show_diff());
        assert_eq!(app.message.as_deref(), Some("No file to compare"));
        assert!(
            !app.take_jobs()
                .into_iter()
                .any(|job| matches!(job, Job::GitDiff { .. }))
        );
    }

    #[test]
    fn enter_on_empty_input_reruns_recent_command() {
        let mut app = App::new(Buffer::from_text("abc"), None);
        app.recent_command = Some(CommandId::SelectAll);
        app.handle(SemanticAction::OpenCommandBar);
        bar(&mut app, CommandBarAction::Submit);
        assert_eq!(app.buffer().selected_text(), "abc");
    }

    #[test]
    fn arrows_pick_suggestion_and_errors_surface_as_message() {
        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "zzz");
        bar(&mut app, CommandBarAction::Submit);
        assert_eq!(app.message.as_deref(), Some("Unknown command: zzz"));
        assert_eq!(app.focus(), Focus::CommandBar);

        bar(&mut app, CommandBarAction::Close);
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "goto abc");
        bar(&mut app, CommandBarAction::Submit);
        assert_eq!(app.message.as_deref(), Some("Invalid line number: abc"));
        assert_eq!(app.recent_command, None);

        app.handle(SemanticAction::OpenCommandBar);
        bar(&mut app, CommandBarAction::SelectPrev);
        bar(&mut app, CommandBarAction::Submit);
        assert!(app.should_quit);
    }

    #[test]
    fn find_jumps_to_the_first_match_then_next_and_previous() {
        let mut app = App::new(Buffer::from_text("one two one two"), None);
        for _ in 0..8 {
            app.handle(SemanticAction::Move {
                movement: Movement::Right,
                extend: false,
            });
        }
        run(&mut app, "find one");
        assert_eq!(app.buffer().selected_text(), "one");
        assert_eq!(app.buffer().selection().head, 0);
        assert_eq!(app.message.as_deref(), Some("1 of 2"));
        assert_eq!(app.recent_command, Some(CommandId::Find));

        app.handle(SemanticAction::FindNext);
        assert_eq!(app.buffer().selection().from(), 8);
        assert_eq!(app.message.as_deref(), Some("2 of 2"));
        app.handle(SemanticAction::FindNext);
        assert_eq!(app.message.as_deref(), Some("1 of 2"));
        app.handle(SemanticAction::FindPrevious);
        assert_eq!(app.message.as_deref(), Some("2 of 2"));

        run(&mut app, "find One");
        assert_eq!(app.message.as_deref(), Some("Not found"));
        assert_eq!(app.buffer().selection().from(), 8);
        app.handle(SemanticAction::FindNext);
        assert_eq!(app.message.as_deref(), Some("Not found"));

        let mut fresh = App::new(Buffer::from_text("one"), None);
        fresh.handle(SemanticAction::FindNext);
        assert_eq!(fresh.message.as_deref(), Some("Nothing to find"));
        fresh.handle(SemanticAction::StartReplace);
        fresh.handle(SemanticAction::Replace(ReplaceAction::Next));
        assert_eq!(fresh.message.as_deref(), Some("Nothing to replace"));
        assert_eq!(fresh.buffer().rope().to_string(), "one");
    }

    #[test]
    fn replace_mode_types_the_new_word_then_down_and_up() {
        let mut app = App::new(Buffer::from_text("cat cat cat"), None);
        run(&mut app, "find cat");
        app.handle(SemanticAction::StartReplace);
        assert_eq!(app.focus(), Focus::Replace);
        assert_eq!(app.replace_field(), "cat → ");

        app.handle(SemanticAction::Replace(ReplaceAction::Insert(
            "kitten".into(),
        )));
        assert_eq!(app.replace_field(), "cat → kitten");
        app.handle(SemanticAction::Replace(ReplaceAction::Next));
        assert_eq!(app.buffer().rope().to_string(), "kitten cat cat");
        assert_eq!(app.buffer().selected_text(), "cat");
        assert_eq!(app.message.as_deref(), Some("Replaced 1, 1 of 2"));
        assert!(app.is_dirty());

        app.handle(SemanticAction::Replace(ReplaceAction::Undo));
        assert_eq!(app.buffer().rope().to_string(), "cat cat cat");
        assert_eq!(app.message.as_deref(), Some("Undid replace"));
        assert!(!app.is_dirty());

        app.handle(SemanticAction::Replace(ReplaceAction::All));
        assert_eq!(app.buffer().rope().to_string(), "kitten kitten kitten");
        assert_eq!(app.message.as_deref(), Some("Replaced 3"));
        app.handle(SemanticAction::Replace(ReplaceAction::Undo));
        assert_eq!(app.buffer().rope().to_string(), "cat cat cat");
        assert_eq!(app.buffer().selected_text(), "cat");
    }

    #[test]
    fn replace_field_cuts_a_long_selection_with_an_ellipsis() {
        let mut app = App::new(Buffer::from_text(&"a".repeat(40)), None);
        app.buffer_mut().select_all();
        app.handle(SemanticAction::StartReplace);
        let field = app.replace_field();
        let head = field.split(" → ").next().unwrap_or("");
        assert!(head.ends_with("..."), "{field}");
        assert!(head.width() <= 24, "{field}");
        app.handle(SemanticAction::Replace(ReplaceAction::Insert("b".into())));
        assert!(
            app.replace_field().ends_with(" → b"),
            "{}",
            app.replace_field()
        );
    }

    #[test]
    fn replace_with_nothing_deletes_the_match() {
        let mut app = App::new(Buffer::from_text("aa"), None);
        run(&mut app, "find aa");
        app.handle(SemanticAction::StartReplace);
        assert_eq!(app.replace_field(), "aa → ");
        app.handle(SemanticAction::Replace(ReplaceAction::Next));
        assert_eq!(app.buffer().rope().to_string(), "");
        assert_eq!(app.message.as_deref(), Some("Replaced 1"));
    }

    #[test]
    fn find_query_stays_on_its_own_editor() {
        let mut app = App::new(Buffer::from_text("alpha beta alpha"), None);
        run(&mut app, "find alpha");
        run(&mut app, "split-right");
        app.handle(SemanticAction::FindNext);
        assert_eq!(app.message.as_deref(), Some("Nothing to find"));
        assert_eq!(app.buffer().rope().to_string(), "");

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        app.handle(SemanticAction::FindNext);
        assert_eq!(app.buffer().selected_text(), "alpha");
        assert_eq!(app.buffer().selection().from(), 11);
        assert_eq!(app.message.as_deref(), Some("2 of 2"));
    }

    #[test]
    fn find_mode_jumps_as_each_character_is_typed() {
        let mut app = App::new(Buffer::from_text("cat cot cat"), None);
        app.handle(SemanticAction::StartFind);
        assert_eq!(app.focus(), Focus::Find);
        assert_eq!(
            app.find_mode.as_ref().map(|mode| mode.query.as_str()),
            Some("")
        );

        app.handle(SemanticAction::Find(FindAction::Insert("c".into())));
        assert_eq!(app.buffer().selected_text(), "c");
        assert_eq!(app.buffer().selection().head, 0);
        assert_eq!(app.message.as_deref(), Some("1 of 3"));

        app.handle(SemanticAction::Find(FindAction::Insert("a".into())));
        assert_eq!(app.buffer().selected_text(), "ca");
        assert_eq!(app.message.as_deref(), Some("1 of 2"));

        app.handle(SemanticAction::Find(FindAction::Insert("t".into())));
        assert_eq!(app.buffer().selected_text(), "cat");
        assert_eq!(app.message.as_deref(), Some("1 of 2"));

        app.handle(SemanticAction::Find(FindAction::Next));
        assert_eq!(app.buffer().selection().from(), 8);
        assert_eq!(app.message.as_deref(), Some("2 of 2"));
        app.handle(SemanticAction::Find(FindAction::Prev));
        assert_eq!(app.buffer().selection().from(), 0);
        assert_eq!(app.message.as_deref(), Some("1 of 2"));

        app.handle(SemanticAction::Find(FindAction::Backspace));
        assert_eq!(app.find_mode.as_ref().unwrap().query, "ca");
        assert_eq!(app.buffer().selected_text(), "ca");

        app.handle(SemanticAction::Find(FindAction::Close));
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.buffer().selected_text(), "ca");

        app.handle(SemanticAction::FindNext);
        assert_eq!(app.buffer().selected_text(), "ca");
        assert_eq!(app.buffer().selection().from(), 8);

        app.handle(SemanticAction::StartFind);
        assert_eq!(app.find_mode.as_ref().unwrap().query, "ca");
        assert_eq!(app.buffer().selected_text(), "ca");
        assert_eq!(app.buffer().selection().from(), 0);
        assert_eq!(app.message.as_deref(), Some("1 of 2"));
        app.handle(SemanticAction::Find(FindAction::Submit));
        assert_eq!(app.focus(), Focus::Editor);
    }

    #[test]
    fn file_find_lists_matches_then_opens_the_file_in_find_mode() {
        let (dir, _guard) = temp_dir();
        std::fs::create_dir(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("lib.rs"), "cat").unwrap();
        std::fs::write(dir.join("one.txt"), "cat cat").unwrap();
        std::fs::write(dir.join("two.txt"), "dog").unwrap();

        let mut app = App::new(Buffer::from_text("untouched"), None);
        app.explorer = Explorer::new(dir.clone());
        app.explorer.open = true;
        app.explorer.focused = true;
        let mut src = file_entry("src");
        src.is_dir = true;
        app.explorer.set_entries(vec![
            src,
            file_entry("src/lib.rs"),
            file_entry("one.txt"),
            file_entry("two.txt"),
        ]);

        app.handle(SemanticAction::StartFind);
        assert_eq!(app.focus(), Focus::Find);
        assert_eq!(app.buffer().rope().to_string(), "untouched");
        app.handle(SemanticAction::Find(FindAction::Insert("cat".into())));
        app.handle(SemanticAction::Find(FindAction::Submit));
        assert_eq!(app.focus(), Focus::Sidebar);
        assert_eq!(app.message.as_deref(), Some("Searching…"));
        finish_jobs(&mut app);

        let rows: Vec<_> = app
            .explorer
            .visible_rows()
            .iter()
            .map(|row| (row.entry.name.as_str(), row.hits))
            .collect();
        assert_eq!(
            rows,
            [("src", None), ("lib.rs", Some(1)), ("one.txt", Some(2))]
        );
        assert_eq!(app.message.as_deref(), Some("3 matches in 2 files"));
        assert_eq!(app.explorer.file_query.as_deref(), Some("cat"));

        app.handle(SemanticAction::Sidebar(SidebarAction::Down {
            extend: false,
        }));
        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        finish_jobs(&mut app);
        assert_eq!(app.focus(), Focus::Find);
        assert_eq!(app.find_mode.as_ref().unwrap().query, "cat");
        assert_eq!(app.buffer().selected_text(), "cat");
        assert_eq!(app.buffer().rope().to_string(), "cat cat");

        app.handle(SemanticAction::Find(FindAction::Files));
        assert_eq!(app.focus(), Focus::Sidebar);
        assert_eq!(app.explorer.file_query.as_deref(), Some("cat"));
        assert_eq!(app.explorer.visible_rows().len(), 3);

        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        assert_eq!(app.focus(), Focus::Sidebar);
        assert!(app.explorer.file_query.is_none());
        let names: Vec<_> = app
            .explorer
            .visible_rows()
            .iter()
            .map(|row| row.entry.name.as_str())
            .collect();
        assert_eq!(names, ["src", "one.txt", "two.txt"]);

        app.handle(SemanticAction::StartFind);
        assert_eq!(app.find_mode.as_ref().unwrap().query, "cat");
        app.handle(SemanticAction::Find(FindAction::Close));
        assert_eq!(app.focus(), Focus::Sidebar);
        assert!(app.find_mode.is_none());
    }

    #[test]
    fn filter_replace_changes_marked_files_or_every_match() {
        let (dir, _guard) = temp_dir();
        std::fs::write(dir.join("one.txt"), "glowworm glowworm").unwrap();
        std::fs::write(dir.join("two.txt"), "glowworm").unwrap();
        let mut app = App::new(Buffer::from_text("untouched"), None);
        app.explorer = Explorer::new(dir.clone());
        app.explorer.open = true;
        app.explorer.focused = true;
        app.explorer
            .set_entries(vec![file_entry("one.txt"), file_entry("two.txt")]);

        app.handle(SemanticAction::StartFind);
        app.handle(SemanticAction::Find(FindAction::Insert("glowworm".into())));
        app.handle(SemanticAction::Find(FindAction::Submit));
        finish_jobs(&mut app);
        assert!(app.filtering());
        app.handle(SemanticAction::Sidebar(SidebarAction::Mark));
        assert!(app.explorer.is_marked(Path::new("one.txt")));

        app.handle(SemanticAction::StartReplace);
        assert_eq!(app.focus(), Focus::Replace);
        assert_eq!(app.replace_field(), "glowworm → ");
        app.handle(SemanticAction::Replace(ReplaceAction::Insert(
            "firefly".into(),
        )));
        app.handle(SemanticAction::Replace(ReplaceAction::Submit));
        finish_jobs(&mut app);
        finish_jobs(&mut app);
        assert_eq!(
            std::fs::read_to_string(dir.join("one.txt")).unwrap(),
            "firefly firefly"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("two.txt")).unwrap(),
            "glowworm"
        );
        assert_eq!(app.message.as_deref(), Some("Replaced 2 matches in 1 file"));
        assert_eq!(app.focus(), Focus::Sidebar);

        app.explorer.clear_marks();
        app.handle(SemanticAction::StartReplace);
        assert_eq!(app.replace_field(), "glowworm → firefly");
        for _ in 0.."firefly".len() {
            app.handle(SemanticAction::Replace(ReplaceAction::Backspace));
        }
        app.handle(SemanticAction::Replace(ReplaceAction::Insert(
            "lamp".into(),
        )));
        app.handle(SemanticAction::Replace(ReplaceAction::Submit));
        finish_jobs(&mut app);
        finish_jobs(&mut app);
        assert_eq!(
            std::fs::read_to_string(dir.join("two.txt")).unwrap(),
            "lamp"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("one.txt")).unwrap(),
            "firefly firefly"
        );
    }

    #[test]
    fn replace_mode_reopens_with_the_last_replacement() {
        let mut app = App::new(Buffer::from_text("cat cat"), None);
        run(&mut app, "find cat");
        app.handle(SemanticAction::StartReplace);
        app.handle(SemanticAction::Replace(ReplaceAction::Insert(
            "kitten".into(),
        )));
        app.handle(SemanticAction::Replace(ReplaceAction::Close));
        app.handle(SemanticAction::StartReplace);
        assert_eq!(app.replace_field(), "cat → kitten");

        app.handle(SemanticAction::Replace(ReplaceAction::Next));
        app.handle(SemanticAction::Replace(ReplaceAction::Close));
        app.handle(SemanticAction::StartReplace);
        assert_eq!(app.replace_field(), "cat → kitten");

        run(&mut app, "split-right");
        app.handle(SemanticAction::StartReplace);
        assert_eq!(app.replace_field(), " → ");
    }

    #[test]
    fn find_keeps_spaces_inside_the_text() {
        let mut app = App::new(Buffer::from_text("one two one"), None);
        run(&mut app, "find two one");
        assert_eq!(app.buffer().selected_text(), "two one");
        assert_eq!(app.message.as_deref(), Some("1 of 1"));
    }

    fn run(app: &mut App, input: &str) {
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(app, input);
        bar(app, CommandBarAction::Submit);
    }

    #[test]
    fn bare_number_goes_to_line() {
        let mut app = App::new(numbered_lines(10), None);
        run(&mut app, " 7 ");
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.buffer().cursor_line_col(), (6, 0));
        assert_eq!(app.recent_command, Some(CommandId::GotoLine));

        run(&mut app, "0");
        assert_eq!(app.message.as_deref(), Some("Invalid line number: 0"));
    }

    #[test]
    fn right_accepts_the_closest_folder_or_file_name() {
        let mut app = App::new(Buffer::new(), None);
        let mut examples = file_entry("examples");
        examples.is_dir = true;
        let mut extra = file_entry("extra");
        extra.is_dir = true;
        let mut src = file_entry("src");
        src.is_dir = true;
        let mut ui = file_entry("src/ui");
        ui.is_dir = true;
        let main = file_entry("src/main.rs");
        focus_tree(
            &mut app,
            PathBuf::from("/work/duckx-code"),
            vec![examples, extra, src, ui, main],
        );
        app.explorer.enter_select();
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "move ex");
        assert_eq!(app.argument_ghost().as_deref(), Some("tra"));
        bar(&mut app, CommandBarAction::AcceptHint);
        assert_eq!(app.command_bar.as_ref().unwrap().input, "move extra");
        assert_eq!(app.argument_ghost(), None);

        app.command_bar = None;
        app.explorer.move_selection(2, false);
        app.explorer.expand(false);
        app.explorer.expand(false);
        assert_eq!(app.explorer.selected(), Some(Path::new("src/ui")));
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "rename m");
        assert_eq!(app.argument_ghost().as_deref(), Some("ain.rs"));
        bar(&mut app, CommandBarAction::AcceptHint);
        assert_eq!(app.command_bar.as_ref().unwrap().input, "rename main.rs");

        app.explorer.blur();
        app.command_bar = None;
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "save src/m");
        assert_eq!(app.argument_ghost().as_deref(), Some("ain.rs"));

        app.command_bar = None;
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "goto 4");
        assert_eq!(app.argument_ghost(), None);
        bar(&mut app, CommandBarAction::AcceptHint);
        assert_eq!(app.command_bar.as_ref().unwrap().input, "goto 4");
    }

    #[test]
    fn tab_keeps_numeric_input() {
        let mut app = App::new(numbered_lines(10), None);
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "42");
        bar(&mut app, CommandBarAction::Complete);
        assert_eq!(app.command_bar.as_ref().unwrap().input, "42");
    }

    #[test]
    fn tab_switches_the_command_bar_and_the_assistant() {
        let mut app = App::new(Buffer::from_text("hi"), None);
        app.handle(SemanticAction::OpenCommandBar);
        assert_eq!(app.focus(), Focus::CommandBar);
        bar(&mut app, CommandBarAction::ToChat);
        assert!(app.command_bar.is_none());
        assert!(app.agent.open && app.agent.focused);
        assert_eq!(app.focus(), Focus::Agent);
        app.handle(SemanticAction::OpenCommandBar);
        assert_eq!(app.focus(), Focus::CommandBar);
        assert!(app.agent.open);
        bar(&mut app, CommandBarAction::ToChat);
        assert_eq!(app.focus(), Focus::Agent);
    }

    #[test]
    fn a_prompt_tells_the_model_the_cursor_line() {
        let mut app = App::new(
            Buffer::from_text("one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n"),
            Some(PathBuf::from("examples/lang/python.py")),
        );
        for _ in 0..7 {
            app.handle(SemanticAction::Move {
                movement: Movement::Down,
                extend: false,
            });
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.attach_agent(tx);
        app.ai.model = "qwen".into();
        app.agent.prompt = "add hello".into();
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Submit));
        let crate::agent::AgentCommand::Turn { prompt, .. } = rx.try_recv().unwrap() else {
            panic!("prompt was not sent");
        };
        assert!(prompt.starts_with("add hello\n"), "{prompt}");
        assert!(prompt.contains("editor_state:"), "{prompt}");
        assert!(prompt.contains("python.py"), "{prompt}");
        assert!(prompt.contains("line: 8"), "{prompt}");
        assert_eq!(app.agent.transcript.last().unwrap().text, "add hello");
    }

    #[test]
    fn mutating_tools_wait_for_allow_or_deny() {
        let root = std::env::temp_dir().join(format!(
            "duckx-approve-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("demo.txt");
        std::fs::write(&file, "hello\n").unwrap();
        let mut app = App::new(Buffer::from_text("hello\n"), Some(file.clone()));
        app.explorer = crate::explorer::Explorer::new(root.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.attach_agent(tx);
        app.ai.model = "qwen".into();
        app.agent.busy = true;
        app.agent.turn = 1;
        app.agent.open = true;
        app.agent.focused = true;
        let args = serde_json::json!({"path": file, "find": "hello", "replace": "hi"}).to_string();
        app.handle_agent(crate::agent::AgentEvent::Tool {
            id: 1,
            call_id: "c1".into(),
            name: "apply_edit".into(),
            arguments: args.clone(),
        });
        assert!(app.agent.pending.is_some());
        assert!(app.agent.status.contains("approve"), "{}", app.agent.status);
        assert!(rx.try_recv().is_err(), "tool must not run before Allow");

        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "n".into(),
        )));
        let crate::agent::AgentCommand::ToolResult { content, .. } = rx.try_recv().unwrap() else {
            panic!("deny must reply to the worker");
        };
        assert!(content.contains("denied"), "{content}");
        assert!(app.agent.pending.is_none());
        assert_eq!(app.buffer().rope().to_string(), "hello\n");

        app.agent.busy = true;
        app.handle_agent(crate::agent::AgentEvent::Tool {
            id: 1,
            call_id: "c2".into(),
            name: "apply_edit".into(),
            arguments: args,
        });
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Submit));
        assert!(app.agent.pending.is_none());
        assert_eq!(app.buffer().rope().to_string(), "hi\n");
        let crate::agent::AgentCommand::ToolResult { content, .. } = rx.try_recv().unwrap() else {
            panic!("allow must reply");
        };
        assert!(content.contains("Replaced"), "{content}");

        app.ai.auto_approve = true;
        app.agent.busy = true;
        app.handle_agent(crate::agent::AgentEvent::Tool {
            id: 1,
            call_id: "c3".into(),
            name: "apply_edit".into(),
            arguments: serde_json::json!({"path": file, "find": "hi", "replace": "hey"})
                .to_string(),
        });
        assert!(app.agent.pending.is_none());
        assert_eq!(app.buffer().rope().to_string(), "hey\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn approval_buttons_move_with_keys_and_enter_confirms_selection() {
        let root = std::env::temp_dir().join(format!(
            "duckx-approve-btn-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("demo.txt");
        std::fs::write(&file, "hello\n").unwrap();
        let mut app = App::new(Buffer::from_text("hello\n"), Some(file.clone()));
        app.explorer = crate::explorer::Explorer::new(root.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.attach_agent(tx);
        app.ai.model = "qwen".into();
        app.agent.busy = true;
        app.agent.turn = 1;
        app.agent.open = true;
        app.agent.focused = true;
        let args = serde_json::json!({"path": file, "find": "hello", "replace": "hi"}).to_string();
        app.handle_agent(crate::agent::AgentEvent::Tool {
            id: 1,
            call_id: "c1".into(),
            name: "apply_edit".into(),
            arguments: args,
        });
        let pending = app.agent.pending.as_ref().expect("pending");
        assert_eq!(
            pending.choice,
            crate::agent::ApprovalChoice::Yes,
            "Yes is the default selection"
        );
        assert!(
            pending.summary.contains("apply_edit"),
            "{}",
            pending.summary
        );
        assert!(pending.summary.contains("- hello"), "{}", pending.summary);
        assert!(pending.summary.contains("+ hi"), "{}", pending.summary);
        assert!(
            !pending.summary.contains("[y]"),
            "buttons are separate from the card"
        );

        // Typing into the prompt must not leak while approval is open.
        let before = app.agent.prompt.clone();
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "leak".into(),
        )));
        assert_eq!(app.agent.prompt, before);

        use crate::agent::ApprovalChoice as C;
        let choice = |app: &App| app.agent.pending.as_ref().unwrap().choice;
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Move {
            right: true,
            extend: false,
        }));
        assert_eq!(choice(&app), C::Session);
        app.handle(SemanticAction::OpenCommandBar); // Tab cycles
        assert_eq!(choice(&app), C::No);
        app.handle(SemanticAction::OpenCommandBar); // wraps
        assert_eq!(choice(&app), C::Yes);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "l".into(),
        )));
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "l".into(),
        )));
        assert_eq!(choice(&app), C::No);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "l".into(),
        )));
        assert_eq!(choice(&app), C::No, "clamped at the right edge");
        // Enter confirms No.
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Submit));
        let crate::agent::AgentCommand::ToolResult { content, .. } = rx.try_recv().unwrap() else {
            panic!("deny must reply");
        };
        assert!(content.contains("denied"), "{content}");
        assert!(app.agent.pending.is_none());
        assert_eq!(app.buffer().rope().to_string(), "hello\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn session_approve_test_app(
        tag: &str,
    ) -> (
        App,
        tokio::sync::mpsc::UnboundedReceiver<crate::agent::AgentCommand>,
        std::path::PathBuf,
    ) {
        let root = std::env::temp_dir().join(format!(
            "duckx-session-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut app = App::new(Buffer::from_text(""), None);
        app.explorer = crate::explorer::Explorer::new(root.clone());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.attach_agent(tx);
        app.ai.model = "qwen".into();
        app.agent.busy = true;
        app.agent.turn = 1;
        (app, rx, root)
    }

    fn send_create(app: &mut App, call: &str, path: &std::path::Path) {
        let args = serde_json::json!({"path": path.display().to_string(), "text": "x"}).to_string();
        app.handle_agent(crate::agent::AgentEvent::Tool {
            id: 1,
            call_id: call.into(),
            name: "create_file".into(),
            arguments: args,
        });
    }

    #[test]
    fn session_approval_allowlists_only_that_tool_until_new_chat() {
        let (mut app, _rx, root) = session_approve_test_app("allow");
        send_create(&mut app, "c1", &root.join("a.txt"));
        assert!(app.agent.pending.as_ref().unwrap().offers_session());
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "a".into(),
        )));
        assert!(app.agent.pending.is_none());
        assert!(app.agent.session_allow.contains("create_file"));
        assert_eq!(app.agent.session_allow.len(), 1, "only that tool name");

        // Same tool again: no prompt.
        app.agent.busy = true;
        send_create(&mut app, "c2", &root.join("b.txt"));
        assert!(
            app.agent.pending.is_none(),
            "session-approved tool must not ask again"
        );

        // Different mutating tool still asks.
        app.handle_agent(crate::agent::AgentEvent::Tool {
            id: 1,
            call_id: "c3".into(),
            name: "save".into(),
            arguments: "{}".into(),
        });
        assert!(
            app.agent.pending.is_some(),
            "other tools still need approval"
        );
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Close));

        let screen_status = app.agent.session_allow.iter().cloned().collect::<Vec<_>>();
        assert_eq!(screen_status, vec!["create_file".to_string()]);

        // /new clears the allowlist once the turn is done.
        app.agent.busy = false;
        app.clear_agent_chat();
        assert!(app.agent.session_allow.is_empty());
        app.agent.busy = true;
        app.agent.turn = 1;
        send_create(&mut app, "c4", &root.join("c.txt"));
        assert!(
            app.agent.pending.is_some(),
            "after /new the tool asks again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn enter_on_session_button_and_ctrl_l_clear() {
        let (mut app, _rx, root) = session_approve_test_app("enter");
        send_create(&mut app, "c1", &root.join("a.txt"));
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Move {
            right: true,
            extend: false,
        }));
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Submit));
        assert!(app.agent.session_allow.contains("create_file"));
        app.agent.busy = false;
        app.handle(SemanticAction::Agent(crate::action::AgentAction::NewChat));
        assert!(app.agent.session_allow.is_empty(), "Ctrl+L clears");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn command_tools_never_offer_session_approval() {
        assert!(!crate::agent::session_approvable("shell"));
        assert!(!crate::agent::session_approvable("run_command"));
        assert!(crate::agent::session_approvable("apply_edit"));
        let mut pending = crate::agent::PendingTool {
            turn: 1,
            call_id: "x".into(),
            name: "run_command".into(),
            arguments: "{}".into(),
            summary: String::new(),
            choice: crate::agent::ApprovalChoice::Yes,
        };
        assert_eq!(pending.choices().len(), 2);
        pending.step(true);
        assert_eq!(pending.choice, crate::agent::ApprovalChoice::No);
    }

    #[test]
    fn the_prompt_moves_and_shift_selects() {
        let mut app = App::new(Buffer::from_text("hi"), None);
        let type_prompt = |app: &mut App, text: &str| {
            app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
                text.into(),
            )));
        };
        type_prompt(&mut app, "hello");
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Move {
            right: false,
            extend: false,
        }));
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Move {
            right: false,
            extend: true,
        }));
        assert_eq!(app.agent.prompt, "hello");
        assert_eq!(app.agent.cursor, 3);
        assert_eq!(app.agent.anchor, 4);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Backspace));
        assert_eq!(app.agent.prompt, "helo");
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Jump {
            end: false,
            extend: false,
        }));
        type_prompt(&mut app, "X");
        assert_eq!(app.agent.prompt, "Xhelo");
        assert_eq!(app.agent.cursor, 1);
    }

    #[test]
    fn ctrl_up_reads_the_transcript_and_ctrl_down_returns() {
        let mut app = App::new(Buffer::from_text("hi"), None);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Above));
        assert!(app.agent.reading);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Line {
            down: false,
            extend: false,
        }));
        assert_eq!(app.agent.scroll, 1);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "x".into(),
        )));
        assert!(app.agent.prompt.is_empty());
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Below));
        assert!(!app.agent.reading);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "x".into(),
        )));
        assert_eq!(app.agent.prompt, "x");
    }

    #[test]
    fn the_prompt_keeps_pasted_newlines_and_joins_on_backspace() {
        let mut app = App::new(Buffer::from_text("hi"), None);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "a\nb".into(),
        )));
        assert_eq!(app.agent.prompt, "a\nb");
        assert_eq!(app.agent.cursor, 3);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Move {
            right: false,
            extend: false,
        }));
        assert_eq!(app.agent.cursor, 2);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Backspace));
        assert_eq!(app.agent.prompt, "ab");
        assert_eq!(app.agent.cursor, 1);
    }

    #[test]
    fn the_prompt_home_end_stay_on_the_current_wrap_row() {
        let mut app = App::new(Buffer::from_text("hi"), None);
        app.set_screen_size(40, 24);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "one\ntwo".into(),
        )));
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Jump {
            end: false,
            extend: false,
        }));
        assert_eq!(app.agent.cursor, 4); // start of "two"
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Jump {
            end: true,
            extend: false,
        }));
        assert_eq!(app.agent.cursor, 7); // end of "two"
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Line {
            down: false,
            extend: false,
        }));
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Jump {
            end: false,
            extend: false,
        }));
        assert_eq!(app.agent.cursor, 0);
    }

    #[test]
    fn the_prompt_steps_over_a_thai_cluster() {
        let mut app = App::new(Buffer::from_text("hi"), None);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "ที่a".into(),
        )));
        assert_eq!(app.agent.cursor, 4);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Move {
            right: false,
            extend: false,
        }));
        assert_eq!(app.agent.cursor, 3);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Move {
            right: false,
            extend: false,
        }));
        assert_eq!(app.agent.cursor, 0);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Move {
            right: true,
            extend: false,
        }));
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Backspace));
        assert_eq!(app.agent.prompt, "a");
    }

    #[test]
    fn copy_and_paste_through_clipboard() {
        let mut app = App::new(Buffer::from_text("hello world"), None);
        run(&mut app, "paste");
        assert_eq!(app.message.as_deref(), Some("Clipboard is empty"));

        for _ in 0..5 {
            app.handle(SemanticAction::Move {
                movement: Movement::Right,
                extend: true,
            });
        }
        run(&mut app, "copy");
        assert_eq!(app.message.as_deref(), Some("Copied 5 characters"));
        assert_eq!(app.buffer().selected_text(), "hello");

        app.handle(SemanticAction::Move {
            movement: Movement::DocumentEnd,
            extend: false,
        });
        run(&mut app, "paste");
        assert_eq!(app.buffer().rope().to_string(), "hello worldhello");
        assert_eq!(app.recent_command, Some(CommandId::Paste));
    }

    #[test]
    fn ctrl_b_cycles_open_focus_close_and_queues_scan() {
        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(PathBuf::from("/work/repo"));

        app.handle(SemanticAction::ToggleSidebar);
        assert_eq!(app.focus(), Focus::Sidebar);
        assert_eq!(
            app.take_jobs(),
            [
                Job::ScanTree(PathBuf::from("/work/repo"), false),
                Job::GitStatus(PathBuf::from("/work/repo"))
            ]
        );
        assert!(app.take_jobs().is_empty());

        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        assert_eq!(app.focus(), Focus::Editor);
        assert!(app.explorer.open);

        app.handle(SemanticAction::ToggleSidebar);
        assert_eq!(app.focus(), Focus::Sidebar);
        assert!(app.take_jobs().is_empty());

        app.handle(SemanticAction::ToggleSidebar);
        assert_eq!(app.focus(), Focus::Editor);
        assert!(!app.explorer.open);
    }

    #[test]
    fn sidebar_grows_and_shrinks_until_the_screen_limit() {
        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::ResizeSidebar { wider: true });
        assert_eq!(app.sidebar_width(), layout::SIDEBAR_WIDTH);

        app.handle(SemanticAction::ToggleSidebar);
        app.handle(SemanticAction::ResizeSidebar { wider: true });
        assert_eq!(app.sidebar_width(), 34);
        let sidebar = app
            .focus_surfaces()
            .into_iter()
            .find(|(surface, _)| *surface == Surface::Sidebar)
            .unwrap()
            .1;
        assert_eq!(sidebar.width, 34);

        app.sidebar_width = 58;
        app.handle(SemanticAction::ResizeSidebar { wider: true });
        assert_eq!(app.sidebar_width(), 60);
        app.handle(SemanticAction::ResizeSidebar { wider: true });
        assert_eq!(app.message.as_deref(), Some("Sidebar is at its widest"));

        app.sidebar_width = 18;
        app.handle(SemanticAction::ResizeSidebar { wider: false });
        assert_eq!(app.sidebar_width(), 16);
        app.handle(SemanticAction::ResizeSidebar { wider: false });
        assert_eq!(app.message.as_deref(), Some("Sidebar is at its narrowest"));
    }

    #[test]
    fn alt_up_grows_the_agent_panel_and_alt_down_shrinks_it() {
        let mut app = App::new(Buffer::from_text(""), None);
        app.set_screen_size(80, 40);
        app.agent.open = true;
        app.agent.focused = true;
        let start = app.agent_rows();
        assert!(start > 4 && start < 34, "{start}");
        app.handle(SemanticAction::ResizeAgent { taller: true });
        assert_eq!(app.agent_rows(), start + 1);
        app.handle(SemanticAction::ResizeAgent { taller: false });
        assert_eq!(app.agent_rows(), start);
        for _ in 0..80 {
            app.handle(SemanticAction::ResizeAgent { taller: false });
        }
        assert_eq!(app.agent_rows(), 4);
        assert_eq!(app.message.as_deref(), Some("Assistant is at its shortest"));
        for _ in 0..80 {
            app.handle(SemanticAction::ResizeAgent { taller: true });
        }
        assert_eq!(app.agent_rows(), 34);
        assert_eq!(app.message.as_deref(), Some("Assistant is at its tallest"));
    }

    #[test]
    fn agent_taller_and_shorter_commands_open_the_panel_and_resize_it() {
        let mut app = App::new(Buffer::from_text(""), None);
        app.set_screen_size(80, 40);
        run(&mut app, "agent-taller");
        assert_eq!(app.focus(), Focus::Agent);
        let grown = app.agent_rows();
        app.agent.focused = false;
        run(&mut app, "agent-shorter");
        assert_eq!(app.focus(), Focus::Agent);
        assert_eq!(app.agent_rows(), grown - 1);
        assert_eq!(app.recent_command, Some(CommandId::AgentShorter));
    }

    fn alt_key(app: &mut App, code: crossterm::event::KeyCode) {
        let event = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::ALT,
        ));
        let mut burst = crate::agent::PasteBurst::default();
        let action = crate::input::route_flags(
            &event,
            app.focus(),
            app.explorer.selecting,
            app.filtering(),
            app.keys(),
            app.capturing(),
            app.drafting(),
            &mut burst,
            app.explorer_keys(),
        )
        .expect("Alt+arrow is bound");
        app.handle(action);
    }

    #[test]
    fn alt_up_moves_the_last_line_in_the_editor_and_resizes_only_in_the_assistant() {
        use crossterm::event::KeyCode;
        let text = "1\n2\n3 ภาษาไทย\n4\n5\n6\n7\n8 shape\n9 vector";
        let mut app = App::new(Buffer::from_text(text), None);
        app.set_screen_size(80, 40);
        app.handle(SemanticAction::Move {
            movement: Movement::DocumentEnd,
            extend: false,
        });
        let rows = app.agent_rows();
        alt_key(&mut app, KeyCode::Up);
        assert_eq!(
            app.buffer().rope().to_string(),
            "1\n2\n3 ภาษาไทย\n4\n5\n6\n7\n9 vector\n8 shape"
        );
        assert_eq!(
            app.agent_rows(),
            rows,
            "the editor key does not resize the panel"
        );
        alt_key(&mut app, KeyCode::Down);
        assert_eq!(app.buffer().rope().to_string(), text);

        // In the assistant prompt the same keys change the panel height, not the text.
        app.handle(SemanticAction::ToggleAgent);
        assert_eq!(app.focus(), Focus::Agent);
        let rows = app.agent_rows();
        alt_key(&mut app, KeyCode::Up);
        assert_eq!(app.agent_rows(), rows + 1);
        alt_key(&mut app, KeyCode::Down);
        assert_eq!(app.agent_rows(), rows);
        assert_eq!(app.buffer().rope().to_string(), text);
    }

    #[test]
    fn find_next_and_previous_commands_step_through_matches() {
        let mut app = App::new(Buffer::from_text("one two one"), None);
        run(&mut app, "find one");
        assert_eq!(app.message.as_deref(), Some("1 of 2"));
        run(&mut app, "find-next");
        assert_eq!(app.message.as_deref(), Some("2 of 2"));
        assert_eq!(app.recent_command, Some(CommandId::FindNext));
        run(&mut app, "find-previous");
        assert_eq!(app.message.as_deref(), Some("1 of 2"));

        let mut fresh = App::new(Buffer::from_text("one"), None);
        run(&mut fresh, "find-next");
        assert_eq!(fresh.message.as_deref(), Some("Nothing to find"));
    }

    #[test]
    fn select_bracket_command_extends_like_ctrl_shift_bracket() {
        let mut app = App::new(Buffer::from_text("f(a)"), None);
        app.buffer_mut().move_to(1, false);
        run(&mut app, "select-bracket");
        assert_eq!(
            app.buffer().selection(),
            crate::buffer::Selection { anchor: 1, head: 3 }
        );
    }

    #[test]
    fn pane_command_enters_pane_mode_like_ctrl_w() {
        let mut app = App::new(Buffer::from_text(""), None);
        run(&mut app, "pane");
        assert!(app.pane_select.is_some());
        assert_eq!(app.recent_command, Some(CommandId::Pane));
    }

    #[test]
    fn explorer_command_toggles_like_ctrl_b() {
        let mut app = App::new(Buffer::new(), None);
        run(&mut app, "explorer");
        assert!(app.explorer.open);
        assert_eq!(app.focus(), Focus::Sidebar);
    }

    #[test]
    fn scan_results_for_another_root_are_ignored_and_enter_opens_a_file() {
        use crate::explorer::FileEntry;

        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::ToggleSidebar);
        let file = FileEntry {
            path: PathBuf::from("main.rs"),
            name: "main.rs".into(),
            is_dir: false,
            depth: 1,
        };
        app.handle_event(AppEvent::TreeScanned {
            root: PathBuf::from("/elsewhere"),
            entries: vec![file.clone()],
        });
        assert!(app.explorer.entries().is_empty());

        app.handle_event(AppEvent::TreeScanned {
            root: app.explorer.root.clone(),
            entries: vec![file],
        });
        assert!(!app.explorer.loading);
        app.take_jobs();
        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        let jobs = app.take_jobs();
        assert!(
            matches!(jobs.as_slice(), [Job::LoadFile { .. }]),
            "{jobs:?}"
        );
        let event = crate::jobs::run(jobs.into_iter().next().unwrap());
        app.handle_event(event);
        assert!(
            app.message
                .as_deref()
                .is_some_and(|message| message.contains("Cannot open")),
            "{:?}",
            app.message
        );
        assert_eq!(app.focus(), Focus::Sidebar);
    }

    #[test]
    fn an_outside_change_scans_an_open_tree_once_and_keeps_the_rows() {
        let root = PathBuf::from("/work/repo");
        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(root.clone());
        app.explorer.open = true;
        app.explorer.set_entries(vec![file_entry("keep.rs")]);
        assert_eq!(app.explorer.selected(), Some(Path::new("keep.rs")));

        app.note_fs_changed(Path::new("/elsewhere"));
        assert!(app.take_jobs().is_empty());

        app.explorer.open = false;
        app.note_fs_changed(&root);
        assert!(app.take_jobs().is_empty());
        app.explorer.open = true;

        app.note_fs_changed(&root);
        app.note_fs_changed(&root);
        assert_eq!(
            app.take_jobs(),
            [
                Job::ScanTree(root.clone(), false),
                Job::GitStatus(root.clone())
            ]
        );
        assert!(!app.explorer.loading);
        assert_eq!(app.explorer.selected(), Some(Path::new("keep.rs")));

        app.note_fs_changed(&root);
        assert!(app.take_jobs().is_empty());
        app.handle_event(AppEvent::TreeScanned {
            root: root.clone(),
            entries: vec![file_entry("fresh.rs"), file_entry("keep.rs")],
        });
        assert!(!app.explorer.loading);
        assert_eq!(app.explorer.selected(), Some(Path::new("keep.rs")));
        assert!(
            app.explorer
                .entries()
                .iter()
                .any(|entry| entry.name == "fresh.rs")
        );
        assert_eq!(
            app.take_jobs(),
            [Job::ScanTree(root.clone(), false), Job::GitStatus(root)]
        );
    }

    /// Regression: disk create / delete / rename must refresh the open Explorer
    /// through note_fs_changed → ScanTree → TreeScanned → set_entries without
    /// closing and reopening the sidebar (commit 517ca8a).
    #[test]
    fn disk_create_delete_rename_refresh_open_explorer_without_reopen() {
        let (dir, _guard) = temp_dir();
        std::fs::write(dir.join("keep.txt"), "keep\n").unwrap();
        std::fs::write(dir.join("gone.txt"), "gone\n").unwrap();

        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(dir.clone());
        app.explorer.open = true;
        // Seed the tree the way a first scan would.
        let first = crate::jobs::run(Job::ScanTree(dir.clone(), false));
        app.handle_event(first);
        app.take_jobs();
        let names: Vec<_> = app
            .explorer
            .entries()
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert!(names.contains(&"keep.txt"), "{names:?}");
        assert!(names.contains(&"gone.txt"), "{names:?}");

        // Create, delete, and rename on disk while the sidebar stays open.
        std::fs::write(dir.join("fresh.txt"), "fresh\n").unwrap();
        std::fs::remove_file(dir.join("gone.txt")).unwrap();
        std::fs::rename(dir.join("keep.txt"), dir.join("kept.txt")).unwrap();

        app.note_fs_changed(&dir);
        let jobs = app.take_jobs();
        assert!(
            jobs.iter().any(|j| matches!(j, Job::ScanTree(..))),
            "disk change must queue ScanTree while Explorer is open: {jobs:?}"
        );
        let scan = jobs
            .into_iter()
            .find(|j| matches!(j, Job::ScanTree(..)))
            .expect("ScanTree");
        let event = crate::jobs::run(scan);
        app.handle_event(event);

        let names: Vec<_> = app
            .explorer
            .entries()
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert!(
            names.contains(&"fresh.txt"),
            "create must appear without reopening Explorer: {names:?}"
        );
        assert!(
            names.contains(&"kept.txt"),
            "rename must appear without reopening Explorer: {names:?}"
        );
        assert!(
            !names.contains(&"gone.txt"),
            "delete must disappear without reopening Explorer: {names:?}"
        );
        assert!(
            !names.contains(&"keep.txt"),
            "old rename source must be gone: {names:?}"
        );
        assert!(app.explorer.open, "sidebar must stay open");
    }

    #[test]
    fn focus_shows_one_buffer_and_leaves_the_rest_in_place() {
        let mut app = App::new(Buffer::from_text("alpha"), None);
        run(&mut app, "explorer");
        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        run(&mut app, "split-right");
        app.handle(SemanticAction::InsertChar('R'));
        run(&mut app, "focus");
        assert!(app.focus_mode());
        assert_eq!(app.message.as_deref(), Some("Focus on"));
        assert_eq!(app.buffer().rope().to_string(), "R");

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert!(app.focus_mode());
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.buffer().rope().to_string(), "alpha");

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        run(&mut app, "explorer");
        app.handle(SemanticAction::ToggleSidebar);
        assert!(app.focus_mode());
        assert!(app.explorer.open);
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.buffer().rope().to_string(), "alpha");

        run(&mut app, "focus");
        assert!(!app.focus_mode());
        assert_eq!(app.message.as_deref(), Some("Focus off"));
        app.handle(SemanticAction::ToggleSidebar);
        assert_eq!(app.focus(), Focus::Sidebar);
    }

    #[test]
    fn split_right_keeps_text_and_ctrl_left_returns() {
        let mut app = App::new(Buffer::from_text("alpha"), None);
        let original = app.active_id();
        run(&mut app, "split-right");
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.buffer().rope().to_string(), "");
        assert_ne!(app.active_id(), original);

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.active_id(), original);
        assert_eq!(app.buffer().rope().to_string(), "alpha");

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Right));
        assert_eq!(app.buffer().rope().to_string(), "");
    }

    #[test]
    fn split_down_returns_up_to_the_original() {
        let mut app = App::new(Buffer::from_text("alpha"), None);
        let original = app.active_id();
        run(&mut app, "split-down");
        app.handle(SemanticAction::InsertChar('b'));
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Up));
        assert_eq!(app.active_id(), original);
        assert_eq!(app.buffer().rope().to_string(), "alpha");
    }

    #[test]
    fn close_middle_of_a_nested_split_promotes_the_sibling() {
        let mut app = App::new(Buffer::from_text("alpha"), None);
        let left = app.active_id();
        run(&mut app, "split-right");
        let middle = app.active_id();
        run(&mut app, "split-down");
        let bottom = app.active_id();

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Up));
        assert_eq!(app.active_id(), middle);
        run(&mut app, "close");

        assert_eq!(app.active_id(), bottom);
        assert_eq!(
            app.layout(),
            &Layout::Split {
                axis: Axis::Horizontal,
                first: Box::new(Layout::Leaf(left)),
                second: Box::new(Layout::Leaf(bottom)),
            }
        );
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.buffer().rope().to_string(), "alpha");
    }

    #[test]
    fn close_last_editor_leaves_a_blank_page() {
        let mut app = App::new(Buffer::from_text("alpha"), Some("src/main.rs".into()));
        let id = app.active_id();
        run(&mut app, "close");
        assert!(app.message.is_none());
        assert_eq!(app.active_id(), id);
        assert_eq!(app.buffer().rope().to_string(), "");
        assert!(app.path().is_none());
        assert!(!app.is_dirty());
        assert!(matches!(app.layout(), Layout::Leaf(_)));
    }

    #[test]
    fn split_right_runs_from_the_editor_and_not_from_the_explorer() {
        let mut app = App::new(Buffer::from_text("alpha"), None);
        app.handle(SemanticAction::ToggleSidebar);
        assert_eq!(app.focus(), Focus::Sidebar);
        run(&mut app, "split-right");
        assert_eq!(
            app.message.as_deref(),
            Some("split-right applies to the editor")
        );
        assert_eq!(app.focus(), Focus::CommandBar);
        assert_eq!(app.buffer().rope().to_string(), "alpha");

        app.handle(SemanticAction::CommandBar(CommandBarAction::Close));
        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        assert_eq!(app.focus(), Focus::Editor);
        run(&mut app, "split-right");
        assert_eq!(app.focus(), Focus::Editor);
        assert!(app.explorer.open);
        assert_eq!(app.buffer().rope().to_string(), "");
    }

    #[test]
    fn ctrl_left_does_not_open_a_closed_sidebar() {
        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(PathBuf::from("/work/repo"));
        let editor = app.active_id();

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.active_id(), editor);
        assert!(!app.explorer.open);
        assert!(app.take_jobs().is_empty());

        app.handle(SemanticAction::ToggleSidebar);
        assert_eq!(app.focus(), Focus::Sidebar);
        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        assert_eq!(app.focus(), Focus::Editor);
        app.take_jobs();

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.focus(), Focus::Sidebar);
        assert!(app.explorer.open);
        assert!(app.take_jobs().is_empty());

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.focus(), Focus::Sidebar);

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Right));
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.active_id(), editor);
        assert!(app.explorer.open);
    }

    #[test]
    fn ctrl_arrow_follows_the_pane_under_the_current_one() {
        let mut app = App::new(Buffer::from_text("alpha"), None);
        let top_left = app.active_id();
        run(&mut app, "split-down");
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Up));
        run(&mut app, "split-right");
        let top_right = app.active_id();
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Down));
        run(&mut app, "split-right");
        let bottom_right = app.active_id();
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        run(&mut app, "split-right");

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Up));
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Right));
        assert_eq!(app.active_id(), top_right);

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Down));
        assert_eq!(app.active_id(), bottom_right);

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Up));
        assert_eq!(app.active_id(), top_right);
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.active_id(), top_left);
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.focus(), Focus::Editor);
        assert!(!app.explorer.open);
        assert_eq!(app.buffer().rope().to_string(), "alpha");
    }

    #[test]
    fn escape_clears_filter_before_leaving_sidebar() {
        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::ToggleSidebar);
        app.handle(SemanticAction::Sidebar(SidebarAction::FilterInsert(
            "rs".into(),
        )));
        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        assert_eq!(app.explorer.filter, "");
        assert_eq!(app.focus(), Focus::Sidebar);
        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        assert_eq!(app.focus(), Focus::Editor);
    }

    #[test]
    fn horizontal_scroll_follows_cursor() {
        let mut app = App::new(Buffer::from_text(&"x".repeat(200)), None);
        app.view_mut().resize(50, 10);
        app.handle(SemanticAction::Move {
            movement: Movement::LineEnd,
            extend: false,
        });
        app.scroll_to_cursor();
        assert_eq!(app.view().scroll_x, 200 + 1 - 50);
    }

    fn temp_dir() -> (PathBuf, impl Drop) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("duckx-app-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        struct Guard(PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        (path.clone(), Guard(path))
    }

    fn file_entry(path: &str) -> crate::explorer::FileEntry {
        let path = PathBuf::from(path);
        crate::explorer::FileEntry {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            depth: path.components().count(),
            path,
            is_dir: false,
        }
    }

    fn finish_jobs(app: &mut App) {
        for job in app.take_jobs() {
            let event = crate::jobs::run(job);
            app.handle_event(event);
        }
    }

    fn parsed(text: &str, path: &str) -> App {
        let mut app = App::new(Buffer::from_text(text), Some(path.into()));
        finish_jobs(&mut app);
        assert!(
            app.active_editor()
                .tab()
                .syntax
                .as_ref()
                .is_some_and(|state| state.has_tree()),
            "parsed"
        );
        app
    }

    #[test]
    fn bracket_matching_skips_strings_and_comments_with_a_tree() {
        use crate::brackets::Partner;
        let text = "fn f() {\n    g(\")\", 1); // )\n}\n";
        let mut app = parsed(text, "a.rs");
        let open = text.find("g(").unwrap() + 1;
        let close = text.find("1)").unwrap() + 1;
        app.buffer_mut().move_to(open, false);
        let tab = app.active_editor().tab();
        let found = tab.bracket_match(0, 10).unwrap();
        assert_eq!(found.partner, Partner::Found(close));
        // The `)` in the string and the one in the comment get no color.
        let colors: Vec<usize> = tab
            .bracket_colors(0, 10)
            .iter()
            .map(|(at, _)| *at)
            .collect();
        assert!(!colors.contains(&text.find("\")").unwrap().saturating_add(1)));
        assert!(!colors.contains(&text.rfind(')').unwrap()));
        assert!(colors.contains(&open) && colors.contains(&close));
        // In the string, the `)` there pairs with nothing: no error mark either.
        let in_string = text.find("\")").unwrap() + 1;
        app.buffer_mut().move_to(in_string, false);
        assert_eq!(app.active_editor().tab().bracket_match(0, 10), None);
        // Brackets in one comment pair with each other.
        let text = "// see (a [b])\nfn f() {}\n";
        let mut app = parsed(text, "a.rs");
        app.buffer_mut().move_to(text.find('[').unwrap(), false);
        let found = app.active_editor().tab().bracket_match(0, 10).unwrap();
        assert_eq!(found.partner, Partner::Found(text.find(']').unwrap()));
        // An unclosed bracket in code is marked; one in a comment is not.
        let text = "fn f() {\n    g(1;\n}\n";
        let mut app = parsed(text, "a.rs");
        app.buffer_mut()
            .move_to(text.find("g(").unwrap() + 1, false);
        let found = app.active_editor().tab().bracket_match(0, 10).unwrap();
        assert_eq!(found.partner, Partner::Unmatched);
    }

    #[test]
    fn a_partner_off_screen_shows_nothing() {
        let body = "    x;\n".repeat(50);
        let text = format!("fn f() {{\n{body}}}\n");
        let mut app = parsed(&text, "a.rs");
        app.buffer_mut().move_to(text.find('{').unwrap(), false);
        let tab = app.active_editor().tab();
        assert_eq!(tab.bracket_match(0, 20), None);
        assert!(tab.bracket_match(0, 60).is_some());
    }

    #[test]
    fn bracket_colors_in_a_big_parsed_file_stay_bounded() {
        let text = "fn f(a: [u8; 4]) -> Vec<u8> { g(\"(\"); vec![a[0]] }\n".repeat(40_000);
        let app = parsed(&text, "a.rs");
        let tab = app.active_editor().tab();
        let started = std::time::Instant::now();
        let colors = tab.bracket_colors(30_000, 30_040);
        let first = started.elapsed();
        // 12 brackets a line; the `(` in each string is skipped.
        assert_eq!(colors.len(), 40 * 12);
        let again = std::time::Instant::now();
        assert_eq!(tab.bracket_colors(30_000, 30_040), colors);
        assert!(
            again.elapsed() < first,
            "the second call is served from the cache"
        );
        assert!(first < std::time::Duration::from_secs(2), "{first:?}");
        eprintln!("bracket colors over a 40k-line file: {first:?}");
    }

    #[test]
    fn bracket_settings_are_editor_rows_on_by_default_and_commands_flip_them() {
        use crate::settings::{EditorPrefs, SettingId, SettingsFile};
        let (config, _config_guard) = temp_dir();
        let mut app = App::new(Buffer::from_text("(a)"), None);
        app.load_appearance(&config);
        assert!(app.editor_prefs.match_brackets && app.editor_prefs.colorize_brackets);
        let sections = crate::settings::sections();
        let editor = sections
            .iter()
            .find(|section| section.name == "Editor")
            .unwrap();
        let ids: Vec<SettingId> = editor.items.iter().map(|item| item.id).collect();
        assert!(
            ids.contains(&SettingId::MatchBrackets) && ids.contains(&SettingId::ColorizeBrackets)
        );
        let older: SettingsFile = serde_json::from_str(r#"{"editor": {"tab_width": 2}}"#).unwrap();
        assert!(older.editor.match_brackets && older.editor.colorize_brackets);
        let mut prefs = EditorPrefs::default();
        assert_eq!(prefs.choice_label(SettingId::MatchBrackets), "On");
        prefs.set_choice(SettingId::ColorizeBrackets, 1);
        assert!(!prefs.colorize_brackets);
        assert_eq!(prefs.choice_token(SettingId::ColorizeBrackets), "off");
        prefs.reset(SettingId::ColorizeBrackets);
        assert!(prefs.colorize_brackets);

        run(&mut app, "bracket-match");
        assert!(!app.editor_prefs.match_brackets);
        assert_eq!(app.message.as_deref(), Some("Bracket matching off"));
        run(&mut app, "bracket-colors");
        assert!(!app.editor_prefs.colorize_brackets);
        for _ in 0..4 {
            finish_jobs(&mut app);
        }
        let saved = std::fs::read_to_string(config.join("settings.json")).unwrap();
        assert!(saved.contains("\"match_brackets\": false"), "{saved}");
        assert!(saved.contains("\"colorize_brackets\": false"), "{saved}");
        run(&mut app, "bracket-match");
        assert!(app.editor_prefs.match_brackets);
    }

    #[test]
    fn edits_mark_the_buffer_dirty_until_the_text_matches_the_save() {
        let mut app = App::new(Buffer::from_text("hi"), Some("a.rs".into()));
        assert!(!app.is_dirty());
        app.handle(SemanticAction::InsertChar('!'));
        assert!(app.is_dirty());
        app.handle(SemanticAction::DeleteBackward);
        assert!(!app.is_dirty());
        app.handle(SemanticAction::InsertChar('!'));
        app.handle(SemanticAction::Undo);
        assert!(!app.is_dirty());
    }

    #[test]
    fn save_writes_atomically_and_clears_the_dirty_flag() {
        let (dir, _guard) = temp_dir();
        let path = dir.join("main.rs");
        std::fs::write(&path, "old\n").unwrap();
        let mut app = App::new(Buffer::from_text("old\n"), Some(path.clone()));
        app.handle(SemanticAction::InsertChar('!'));
        app.handle(SemanticAction::Save);
        let jobs = app.take_jobs();
        let save = jobs
            .into_iter()
            .find(|job| matches!(job, Job::SaveFile { .. }))
            .expect("save must leave the UI thread");
        let event = crate::jobs::run(save);
        app.handle_event(event);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "!old\n");
        assert!(!app.is_dirty());
        assert!(
            app.message.as_deref().is_some_and(|message| {
                message.starts_with("Saved ") && message.contains(&path.display().to_string())
            }),
            "{:?}",
            app.message
        );
        app.handle(SemanticAction::Quit);
        assert!(app.should_quit);
    }

    #[test]
    fn relative_save_keeps_the_folder_and_refreshes_an_open_sidebar() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::from_text("hi"), None);
        app.explorer = Explorer::new(dir.clone());
        app.explorer.open = true;

        run(&mut app, "save hello.rs");
        let jobs = app.take_jobs();
        let Some(path) = jobs.iter().find_map(|job| match job {
            Job::SaveFile { path, .. } => Some(path),
            _ => None,
        }) else {
            panic!("expected a save job, got {jobs:?}");
        };
        assert!(path.is_absolute(), "{path:?}");
        assert_eq!(
            path.parent(),
            Some(std::path::absolute(&dir).unwrap().as_path())
        );
        assert!(path.ends_with("hello.rs"));

        let saved = dir.join("note.rs");
        run(&mut app, &format!("save {}", saved.display()));
        finish_jobs(&mut app);
        assert_eq!(app.path(), Some(saved.as_path()));
        let jobs = app.take_jobs();
        assert!(
            jobs.iter()
                .any(|job| matches!(job, Job::ScanTree(root, _) if root == &dir)),
            "{jobs:?}"
        );
        assert!(
            jobs.iter()
                .any(|job| matches!(job, Job::GitStatus(root) if root == &dir)),
            "{jobs:?}"
        );
    }

    #[test]
    fn quit_asks_before_discarding_unsaved_edits() {
        let (dir, _guard) = temp_dir();
        let path = dir.join("main.rs");
        std::fs::write(&path, "old\n").unwrap();
        let mut app = App::new(Buffer::from_text("old\n"), Some(path.clone()));
        app.handle(SemanticAction::InsertChar('!'));

        app.handle(SemanticAction::Quit);
        assert!(!app.should_quit);
        assert_eq!(app.focus(), Focus::Prompt);
        app.handle(SemanticAction::Prompt(PromptAction::Cancel));
        assert!(!app.should_quit);
        assert!(app.is_dirty());
        assert_eq!(app.buffer().rope().to_string(), "!old\n");

        app.handle(SemanticAction::Quit);
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert!(app.should_quit);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");

        let mut app = App::new(Buffer::from_text("old\n"), Some(path.clone()));
        app.handle(SemanticAction::InsertChar('!'));
        app.handle(SemanticAction::Quit);
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('y')));
        finish_jobs(&mut app);
        assert!(app.should_quit);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "!old\n");
    }

    #[test]
    fn dialog_arrows_wrap_and_enter_confirms_the_highlight() {
        let mut app = App::new(Buffer::from_text("hi"), Some("a.rs".into()));
        app.handle(SemanticAction::InsertChar('!'));
        app.handle(SemanticAction::Quit);
        assert_eq!(app.prompt.as_ref().unwrap().selected, 0);
        assert_eq!(
            app.prompt
                .as_ref()
                .unwrap()
                .buttons
                .iter()
                .map(|button| button.label)
                .collect::<Vec<_>>(),
            ["Yes", "No", "Cancel"]
        );

        app.handle(SemanticAction::Prompt(PromptAction::Next));
        app.handle(SemanticAction::Prompt(PromptAction::Next));
        app.handle(SemanticAction::Prompt(PromptAction::Next));
        assert_eq!(app.prompt.as_ref().unwrap().selected, 0);
        app.handle(SemanticAction::Prompt(PromptAction::Prev));
        assert_eq!(app.prompt.as_ref().unwrap().selected, 2);
        app.handle(SemanticAction::Prompt(PromptAction::Confirm));
        assert!(app.prompt.is_none());
        assert!(!app.should_quit);
        assert!(app.is_dirty());
    }

    #[test]
    fn untitled_save_asks_for_a_path() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::InsertChar('a'));
        app.handle(SemanticAction::Save);
        assert_eq!(app.command_bar.as_ref().unwrap().input, "save ");
        assert!(app.take_jobs().is_empty());

        let path = dir.join("note.txt");
        run(&mut app, &format!("save {}", path.display()));
        finish_jobs(&mut app);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a");
        assert!(!app.is_dirty());
        assert!(app.path().is_some_and(|open| open.ends_with("note.txt")));
    }

    #[test]
    fn colon_w_saves_colon_q_quits_and_colon_wq_does_both() {
        // `w`, `q` and `wq` are exact aliases, so nothing else gets picked.
        for (typed, id) in [
            ("w", CommandId::Save),
            ("q", CommandId::CloseOrQuit),
            ("wq", CommandId::SaveClose),
        ] {
            let ctx = crate::command::CommandContext::Editor;
            assert_eq!(
                crate::command::find_command(typed, ctx, false).map(|c| c.id),
                Some(id),
                "{typed}"
            );
            assert_eq!(
                crate::command::suggestions(typed, None, ctx, false)
                    .first()
                    .map(|c| c.id),
                Some(id),
                "{typed} must be the top suggestion"
            );
        }

        let (dir, _guard) = temp_dir();
        let path = dir.join("main.rs");
        std::fs::write(&path, "old\n").unwrap();
        let mut app = App::new(Buffer::from_text("old\n"), Some(path.clone()));
        app.handle(SemanticAction::InsertChar('!'));
        run(&mut app, "w");
        finish_jobs(&mut app);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "!old\n");
        assert!(!app.should_quit);

        app.handle(SemanticAction::InsertChar('?'));
        run(&mut app, "wq");
        finish_jobs(&mut app);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "!?old\n");
        assert!(app.should_quit, "wq saves, then quits the last window");
    }

    #[test]
    fn colon_q_quits_the_only_tab_and_closes_one_of_several() {
        let mut app = App::new(Buffer::from_text("a"), None);
        run(&mut app, "q");
        assert!(app.should_quit);

        let mut app = App::new(Buffer::from_text("a"), None);
        app.push_tab(app.active_editor().id);
        assert_eq!(app.active_editor().tabs.len(), 2);
        run(&mut app, "q");
        assert!(!app.should_quit);
        assert_eq!(app.active_editor().tabs.len(), 1);

        let mut app = App::new(Buffer::from_text("a"), None);
        run(&mut app, "split-right");
        run(&mut app, "q");
        assert!(!app.should_quit, "another window is still open");
        run(&mut app, "q");
        assert!(app.should_quit);
    }

    #[test]
    fn colon_q_on_a_dirty_buffer_asks_first() {
        let mut app = App::new(Buffer::from_text("a"), None);
        app.handle(SemanticAction::InsertChar('!'));
        run(&mut app, "q");
        assert_eq!(app.focus(), Focus::Prompt);
        assert!(!app.should_quit);
    }

    #[test]
    fn colon_wq_on_an_untitled_buffer_asks_for_a_path_then_quits() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::InsertChar('a'));
        run(&mut app, "wq");
        assert_eq!(app.command_bar.as_ref().unwrap().input, "save ");
        let path = dir.join("note.txt");
        run(&mut app, &format!("save {}", path.display()));
        finish_jobs(&mut app);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a");
        assert!(app.should_quit);
    }

    #[test]
    fn quit_walks_every_dirty_editor() {
        let mut app = App::new(Buffer::from_text("a"), None);
        app.handle(SemanticAction::InsertChar('!'));
        run(&mut app, "split-right");
        app.handle(SemanticAction::InsertChar('x'));
        app.handle(SemanticAction::Quit);
        assert_eq!(app.focus(), Focus::Prompt);
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert!(!app.should_quit);
        assert_eq!(app.focus(), Focus::Prompt);
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert!(app.should_quit);
    }

    #[test]
    fn close_asks_when_the_pane_is_dirty_and_the_last_pane_becomes_blank() {
        let mut app = App::new(Buffer::from_text("alpha"), None);
        app.handle(SemanticAction::InsertChar('!'));
        run(&mut app, "close");
        assert_eq!(app.focus(), Focus::Prompt);
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert_eq!(app.buffer().rope().to_string(), "");
        assert!(!app.is_dirty());
        assert!(matches!(app.layout(), Layout::Leaf(_)));

        app.handle(SemanticAction::InsertText("alpha".into()));
        let original = app.active_id();
        run(&mut app, "split-right");
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.active_id(), original);
        run(&mut app, "close");
        assert_eq!(app.focus(), Focus::Prompt);
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert_ne!(app.active_id(), original);
        assert_eq!(app.buffer().rope().to_string(), "");
    }

    #[test]
    fn close_all_asks_before_discarding_and_leaves_one_blank_page() {
        let (dir, _guard) = temp_dir();
        let path = dir.join("main.rs");
        std::fs::write(&path, "old\n").unwrap();
        let mut app = App::new(Buffer::from_text("old\n"), Some(path.clone()));
        app.handle(SemanticAction::ToggleSidebar);
        run(&mut app, "close-all");
        assert_eq!(
            app.message.as_deref(),
            Some("close-all applies to the editor")
        );
        app.handle(SemanticAction::CommandBar(CommandBarAction::Close));
        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));

        app.handle(SemanticAction::InsertChar('!'));
        run(&mut app, "split-right");
        app.handle(SemanticAction::InsertChar('x'));

        run(&mut app, "close-all");
        assert_eq!(app.focus(), Focus::Prompt);
        assert!(
            app.prompt
                .as_ref()
                .unwrap()
                .message
                .contains("Save changes to [No Name] before closing?")
        );
        app.handle(SemanticAction::Prompt(PromptAction::Cancel));
        assert_eq!(app.buffer().rope().to_string(), "x");
        assert!(app.is_dirty());
        assert!(matches!(app.layout(), Layout::Split { .. }));

        run(&mut app, "close-all");
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert_eq!(app.focus(), Focus::Prompt);
        assert!(app.prompt.as_ref().unwrap().message.contains("main.rs"));
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('y')));
        finish_jobs(&mut app);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "!old\n");
        assert!(matches!(app.layout(), Layout::Leaf(_)));
        assert_eq!(app.buffer().rope().to_string(), "");
        assert!(!app.is_dirty());
        assert!(app.prompt.is_none());
    }

    #[test]
    fn close_all_asks_for_a_path_when_the_dirty_tab_is_untitled() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::InsertChar('a'));
        run(&mut app, "split-right");
        app.handle(SemanticAction::InsertChar('b'));
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));

        run(&mut app, "close-all");
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('y')));
        assert_eq!(app.command_bar.as_ref().unwrap().input, "save ");
        let path = dir.join("note.txt");
        run(&mut app, &format!("save {}", path.display()));
        finish_jobs(&mut app);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a");
        assert_eq!(app.focus(), Focus::Prompt);
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert!(matches!(app.layout(), Layout::Leaf(_)));
        assert_eq!(app.buffer().rope().to_string(), "");
        assert!(!app.is_dirty());
    }

    #[test]
    fn close_view_closes_only_the_focused_window() {
        let (dir, _guard) = temp_dir();
        std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("lib.rs"), "fn lib() {}\n").unwrap();
        let mut app = App::new(Buffer::new(), None);
        focus_tree(
            &mut app,
            dir,
            vec![file_entry("main.rs"), file_entry("lib.rs")],
        );
        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        finish_jobs(&mut app);
        app.explorer.focused = true;
        app.handle(SemanticAction::Sidebar(SidebarAction::Down {
            extend: false,
        }));
        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        finish_jobs(&mut app);
        let pane = app.active_id();
        assert_eq!(app.editor(pane).tabs().len(), 2);
        app.handle(SemanticAction::InsertChar('!'));

        run(&mut app, "split-right");
        app.handle(SemanticAction::InsertText("keep".into()));
        let other = app.active_id();
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.active_id(), pane);

        run(&mut app, "clean-view");
        assert_eq!(app.focus(), Focus::Prompt);
        assert!(app.prompt.as_ref().unwrap().message.contains("lib.rs"));
        app.handle(SemanticAction::Prompt(PromptAction::Cancel));
        assert_eq!(app.editor(pane).tabs().len(), 2);
        assert_eq!(app.buffer().rope().to_string(), "!fn lib() {}\n");
        assert_eq!(
            app.editor(other).tabs()[0].buffer.rope().to_string(),
            "keep"
        );

        run(&mut app, "close-view");
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert_eq!(app.active_id(), other);
        assert!(matches!(app.layout(), Layout::Leaf(_)));
        assert_eq!(app.buffer().rope().to_string(), "keep");
        assert!(app.is_dirty());
        assert!(app.prompt.is_none());

        run(&mut app, "close-view");
        assert!(app.prompt.as_ref().unwrap().message.contains("[No Name]"));
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert!(matches!(app.layout(), Layout::Leaf(_)));
        assert_eq!(app.buffer().rope().to_string(), "");
        assert!(!app.is_dirty());
    }

    #[test]
    fn cut_and_paste_round_trip_through_the_clipboard() {
        let mut app = App::new(Buffer::from_text("ab\ncd"), None);
        app.handle(SemanticAction::Cut);
        assert_eq!(app.buffer().rope().to_string(), "cd");
        assert_eq!(app.message.as_deref(), Some("Cut 3 characters"));
        app.handle(SemanticAction::Paste);
        assert_eq!(app.buffer().rope().to_string(), "ab\ncd");
        assert!(!app.is_dirty());
    }

    #[test]
    fn sidebar_opens_a_file_and_reuses_an_editor_that_already_has_it() {
        let (dir, _guard) = temp_dir();
        let path = dir.join("main.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();

        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(dir.clone());
        app.explorer.open = true;
        app.explorer.focused = true;
        app.handle_event(AppEvent::TreeScanned {
            root: dir.clone(),
            entries: vec![file_entry("main.rs")],
        });
        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        finish_jobs(&mut app);
        assert_eq!(app.buffer().rope().to_string(), "fn main() {}\n");
        assert!(!app.is_dirty());
        assert_eq!(app.focus(), Focus::Editor);
        assert!(app.path().is_some_and(|open| open.ends_with("main.rs")));
        // The open queued a syntax parse. The next assert checks that focusing
        // the same file does not load it again.
        let _ = app.take_jobs();

        app.handle(SemanticAction::ToggleSidebar);
        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        assert!(app.take_jobs().is_empty());
        assert_eq!(app.buffer().rope().to_string(), "fn main() {}\n");
        assert_eq!(app.focus(), Focus::Editor);
    }

    #[test]
    fn each_pane_keeps_its_own_tabs_and_close_removes_one_tab() {
        let (dir, _guard) = temp_dir();
        std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("lib.rs"), "fn lib() {}\n").unwrap();
        let mut app = App::new(Buffer::new(), None);
        focus_tree(
            &mut app,
            dir.clone(),
            vec![file_entry("main.rs"), file_entry("lib.rs")],
        );
        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        finish_jobs(&mut app);
        assert_eq!(app.editor(app.active_id()).tabs().len(), 1);

        app.explorer.focused = true;
        app.handle(SemanticAction::Sidebar(SidebarAction::Down {
            extend: false,
        }));
        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        finish_jobs(&mut app);
        let pane = app.active_id();
        assert_eq!(app.editor(pane).tabs().len(), 2);
        assert_eq!(app.editor(pane).active_index(), 1);
        assert!(app.path().is_some_and(|path| path.ends_with("lib.rs")));

        app.handle(SemanticAction::CycleTab { next: false });
        assert!(app.path().is_some_and(|path| path.ends_with("main.rs")));
        assert_eq!(app.buffer().rope().to_string(), "fn main() {}\n");
        run(&mut app, "tab-next");
        assert!(app.path().is_some_and(|path| path.ends_with("lib.rs")));

        run(&mut app, "split-right");
        let other = app.active_id();
        assert_ne!(other, pane);
        assert_eq!(app.editor(other).tabs().len(), 1);
        assert_eq!(app.editor(pane).tabs().len(), 2);

        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        run(&mut app, "close");
        assert_eq!(app.active_id(), pane);
        assert_eq!(app.editor(pane).tabs().len(), 1);
        assert!(app.path().is_some_and(|path| path.ends_with("main.rs")));
    }

    #[test]
    fn opening_a_dirty_tab_keeps_it_and_an_edit_cancels_a_load() {
        let (dir, _guard) = temp_dir();
        let path = dir.join("main.rs");
        std::fs::write(&path, "from disk\n").unwrap();
        let mut app = App::new(Buffer::from_text("local"), None);
        app.handle(SemanticAction::InsertChar('!'));
        focus_tree(&mut app, dir, vec![file_entry("main.rs")]);

        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        assert_ne!(app.focus(), Focus::Prompt);
        assert_eq!(app.editor(app.active_id()).tabs().len(), 2);
        app.handle(SemanticAction::CycleTab { next: false });
        assert_eq!(app.buffer().rope().to_string(), "!local");
        app.handle(SemanticAction::CycleTab { next: true });
        assert_eq!(app.buffer().rope().to_string(), "");

        let jobs = app.take_jobs();
        app.handle(SemanticAction::InsertChar('x'));
        let event = crate::jobs::run(jobs.into_iter().next().unwrap());
        app.handle_event(event);
        assert_eq!(app.buffer().rope().to_string(), "x");
        assert_eq!(
            app.message.as_deref(),
            Some("Open cancelled because the buffer changed")
        );

        app.handle(SemanticAction::Undo);
        assert_eq!(app.buffer().rope().to_string(), "");
        run(&mut app, "close");
        assert_eq!(app.editor(app.active_id()).tabs().len(), 1);
        assert_eq!(app.buffer().rope().to_string(), "!local");
        assert!(app.is_dirty());
    }

    #[test]
    fn a_clean_untitled_tab_is_replaced_unless_it_changes_first() {
        let (dir, _guard) = temp_dir();
        std::fs::write(dir.join("main.rs"), "from disk\n").unwrap();
        let mut app = App::new(Buffer::from_text("local"), None);
        focus_tree(&mut app, dir, vec![file_entry("main.rs")]);
        app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
        assert_eq!(app.editor(app.active_id()).tabs().len(), 1);
        let jobs = app.take_jobs();
        app.handle(SemanticAction::InsertChar('x'));
        let event = crate::jobs::run(jobs.into_iter().next().unwrap());
        app.handle_event(event);
        assert_eq!(app.buffer().rope().to_string(), "xlocal");
        assert_eq!(
            app.message.as_deref(),
            Some("Open cancelled because the buffer changed")
        );
    }

    fn focus_tree(app: &mut App, root: PathBuf, entries: Vec<crate::explorer::FileEntry>) {
        app.explorer = Explorer::new(root);
        app.explorer.open = true;
        app.explorer.focused = true;
        app.explorer.set_entries(entries);
    }

    #[test]
    fn reveal_selects_the_focused_file_without_moving_the_cursor() {
        let (dir, _guard) = temp_dir();
        std::fs::create_dir(dir.join("src")).unwrap();
        let file = dir.join("src").join("lib.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), Some(file));
        app.handle(SemanticAction::Move {
            movement: Movement::Right,
            extend: false,
        });
        let cursor = app.buffer().selection().head;

        app.explorer = Explorer::new(dir.clone());
        let mut src = file_entry("src");
        src.is_dir = true;
        app.explorer
            .set_entries(vec![src, file_entry("src/lib.rs"), file_entry("one.txt")]);
        app.explorer.insert_filter("one");
        app.explorer.enter_select();
        app.explorer.commit_mark();
        app.explorer.open = false;

        app.run_command(CommandId::Reveal, None).unwrap();
        assert!(app.explorer.open);
        assert!(!app.explorer.focused);
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.buffer().selection().head, cursor);
        assert!(app.explorer.filter.is_empty());
        assert!(app.explorer.selecting);
        assert!(app.explorer.is_marked(Path::new("one.txt")));
        assert_eq!(
            app.explorer.selected().unwrap(),
            Path::new("src").join("lib.rs")
        );
        assert!(
            app.explorer
                .expanded_paths()
                .iter()
                .any(|path| path == Path::new("src"))
        );
        assert!(app.reveal_file.is_none());
    }

    #[test]
    fn reveal_waits_for_the_scan_and_reports_a_missing_file() {
        let (dir, _guard) = temp_dir();
        std::fs::create_dir(dir.join("src")).unwrap();
        let file = dir.join("src").join("lib.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), Some(file));
        app.explorer = Explorer::new(dir.clone());
        app.explorer.open = true;
        app.explorer.loading = true;

        app.run_command(CommandId::Reveal, None).unwrap();
        assert!(app.message.is_none());
        assert_eq!(
            app.reveal_file.as_deref(),
            Some(Path::new("src").join("lib.rs").as_path())
        );

        let mut src = file_entry("src");
        src.is_dir = true;
        app.handle_event(AppEvent::TreeScanned {
            root: dir.clone(),
            entries: vec![src, file_entry("src/lib.rs")],
        });
        assert!(app.reveal_file.is_none());
        assert_eq!(
            app.explorer.selected().unwrap(),
            Path::new("src").join("lib.rs")
        );
        assert!(app.message.is_none());

        app.explorer.loading = false;
        app.explorer.set_entries(vec![file_entry("one.txt")]);
        let error = app.run_command(CommandId::Reveal, None).unwrap_err();
        assert_eq!(error, "File is not in the explorer");

        let mut unnamed = App::new(Buffer::from_text("draft"), None);
        unnamed.explorer = Explorer::new(dir);
        let error = unnamed.run_command(CommandId::Reveal, None).unwrap_err();
        assert_eq!(error, "No file to reveal");

        app.run_command(CommandId::Focus, None).unwrap();
        app.explorer.open = false;
        app.run_command(CommandId::Reveal, None).unwrap();
        assert!(!app.explorer.open);
        assert!(app.focus_mode());
    }

    #[test]
    fn command_bar_only_offers_the_focused_surface() {
        let mut app = App::new(Buffer::from_text("one\ntwo\nthree\n"), None);
        run(&mut app, "delete");
        assert_eq!(
            app.message.as_deref(),
            Some("delete applies to the explorer")
        );
        assert_eq!(app.focus(), Focus::CommandBar);

        app.command_bar = None;
        app.explorer.open = true;
        app.explorer.focused = true;
        run(&mut app, "goto 2");
        assert_eq!(app.message.as_deref(), Some("goto applies to the editor"));
        assert_eq!(app.buffer().cursor_line_col().0, 0);

        app.command_bar = None;
        app.handle(SemanticAction::OpenCommandBar);
        let names: Vec<_> = crate::command::suggestions(
            "",
            app.recent_for(crate::command::CommandContext::Explorer),
            crate::command::CommandContext::Explorer,
            false,
        )
        .into_iter()
        .map(|spec| spec.name)
        .collect();
        assert_eq!(
            names,
            [
                "file-picker",
                "workspace",
                "find",
                "replace",
                "select",
                "filter",
                "rename",
                "new-file",
                "new-folder",
                "copy-name",
                "copy-path",
                "copy-relative-path",
                "find-next",
                "find-previous",
                "reveal",
                "explorer",
                "wider",
                "narrower",
                "hidden",
                "edge-margin",
                "edge-margin-size",
                "pane",
                "setting",
                "agent-taller",
                "agent-shorter",
                "about",
                "quit"
            ]
        );
    }

    #[test]
    fn setting_and_config_open_the_same_page() {
        let mut app = App::new(Buffer::new(), None);
        run(&mut app, "setting");
        assert_eq!(app.focus(), Focus::Settings);
        assert_eq!(
            app.settings
                .as_ref()
                .map(|page| (page.section, page.row, page.inside)),
            Some((0, 0, false))
        );
        assert_eq!(app.recent_command, Some(CommandId::Settings));

        app.handle(SemanticAction::Settings(SettingsAction::Down));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        assert_eq!(
            app.settings
                .as_ref()
                .map(|page| (page.section, page.row, page.inside)),
            Some((1, 0, true))
        );
        app.handle(SemanticAction::Settings(SettingsAction::Back));
        assert_eq!(app.settings.as_ref().map(|page| page.inside), Some(false));
        app.handle(SemanticAction::Settings(SettingsAction::Back));
        assert_eq!(app.focus(), Focus::Editor);

        app.explorer.open = true;
        app.explorer.focused = true;
        run(&mut app, "config");
        assert_eq!(app.focus(), Focus::Settings);
        app.handle(SemanticAction::Settings(SettingsAction::Back));
        assert_eq!(app.focus(), Focus::Sidebar);
    }

    #[test]
    fn about_opens_over_either_surface_and_esc_closes_it() {
        let mut app = App::new(Buffer::from_text("keep\n"), None);
        app.settings = Some(crate::settings::Page::new());
        run(&mut app, "about");
        assert!(app.about);
        assert!(app.settings.is_none());
        assert_eq!(app.focus(), Focus::About);
        assert_eq!(app.recent_command, Some(CommandId::About));
        assert_eq!(app.buffer().rope().to_string(), "keep\n");

        app.handle(SemanticAction::CloseAbout);
        assert!(!app.about);
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.buffer().rope().to_string(), "keep\n");

        app.explorer.open = true;
        app.explorer.focused = true;
        run(&mut app, "about");
        assert_eq!(app.focus(), Focus::About);
        assert_eq!(app.recent_explorer, Some(CommandId::About));
        app.handle(SemanticAction::CloseAbout);
        assert_eq!(app.focus(), Focus::Sidebar);
    }

    #[test]
    fn appearance_cycles_themes_and_saves_settings_json() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        app.load_appearance(&dir);
        app.settings = Some(crate::settings::Page::new());
        app.handle(SemanticAction::Settings(SettingsAction::Down));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        assert!(
            app.settings
                .as_ref()
                .is_some_and(|page| page.menu.is_some())
        );
        assert_eq!(app.appearance.color.id, "tokyo-night");
        app.handle(SemanticAction::Settings(SettingsAction::Down));
        assert_eq!(app.appearance.color.id, "catppuccin-latte");
        app.handle(SemanticAction::Settings(SettingsAction::Back));
        assert_eq!(app.appearance.color.id, "tokyo-night");
        assert!(app.take_jobs().is_empty());

        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        app.handle(SemanticAction::Settings(SettingsAction::Down));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        assert_eq!(app.appearance.color.id, "catppuccin-latte");
        assert_eq!(app.appearance.syntax.id, "tokyo-night");
        finish_jobs(&mut app);
        app.handle(SemanticAction::Settings(SettingsAction::Down));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        app.handle(SemanticAction::Settings(SettingsAction::Down));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        assert_eq!(app.appearance.syntax.id, "catppuccin-latte");
        finish_jobs(&mut app);

        let saved = std::fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(
            saved.contains("\"color_theme\": \"catppuccin-latte\""),
            "{saved}"
        );
        assert!(
            saved.contains("\"syntax_theme\": \"catppuccin-latte\""),
            "{saved}"
        );
        let (loaded, _file, warning) = crate::theme::Appearance::load(&dir);
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(loaded.color.id, "catppuccin-latte");
        assert_eq!(loaded.syntax.id, "catppuccin-latte");
    }

    fn hidden_workspace() -> (PathBuf, impl Drop) {
        let (dir, guard) = temp_dir();
        for folder in [".claude", ".git", "crates/core", "target"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        for file in [
            ".claude/settings.json",
            ".git/HEAD",
            "crates/core/lib.rs",
            "Cargo.toml",
        ] {
            std::fs::write(dir.join(file), "x\n").unwrap();
        }
        (dir, guard)
    }

    fn tree_names(app: &App) -> Vec<String> {
        app.explorer
            .visible_rows()
            .iter()
            .map(|row| row.entry.name.clone())
            .collect()
    }

    #[test]
    fn show_hidden_refreshes_the_open_tree_and_keeps_folders_expanded() {
        let (dir, _guard) = hidden_workspace();
        let (config, _config_guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        app.load_appearance(&config);
        assert!(!app.file_prefs.show_hidden, "off by default");
        app.explorer = Explorer::new(dir.clone());
        app.explorer.open = true;
        app.queue_tree_scan(true);
        finish_jobs(&mut app);
        app.explorer.set_expanded([PathBuf::from("crates")]);
        assert_eq!(tree_names(&app), ["crates", "core", "target", "Cargo.toml"]);

        run(&mut app, "hidden");
        assert!(app.file_prefs.show_hidden);
        assert_eq!(app.message.as_deref(), Some("Showing hidden files"));
        let jobs = app.take_jobs();
        assert!(
            jobs.iter().any(|job| matches!(job, Job::ScanTree(_, true))),
            "the open tree rescans at once: {jobs:?}"
        );
        for job in jobs {
            let event = crate::jobs::run(job);
            app.handle_event(event);
        }
        assert_eq!(
            tree_names(&app),
            [".claude", "crates", "core", "target", "Cargo.toml"],
            ".git stays hidden; crates stays expanded"
        );
        let saved = std::fs::read_to_string(config.join("settings.json")).unwrap();
        assert!(saved.contains("\"show_hidden\": true"), "{saved}");

        run(&mut app, "hidden");
        finish_jobs(&mut app);
        assert_eq!(tree_names(&app), ["crates", "core", "target", "Cargo.toml"]);
    }

    #[test]
    fn show_hidden_reindexes_the_file_picker() {
        let (dir, _guard) = hidden_workspace();
        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(dir.clone());
        app.queue_index();
        finish_jobs(&mut app);
        let listed = |app: &App| -> Vec<String> {
            let mut files: Vec<String> = app
                .file_index
                .as_ref()
                .map(|index| index.files.iter().map(|f| f.relative.clone()).collect())
                .unwrap_or_default();
            files.sort();
            files
        };
        assert_eq!(listed(&app), ["Cargo.toml", "crates/core/lib.rs"]);

        app.file_prefs.show_hidden = true;
        app.handle(SemanticAction::OpenFilePicker);
        finish_jobs(&mut app);
        assert_eq!(
            listed(&app),
            [".claude/settings.json", "Cargo.toml", "crates/core/lib.rs"],
            "no .git files"
        );
    }

    #[test]
    fn edge_margin_is_an_appearance_row_off_by_default_and_saved() {
        use crate::settings::{SettingId, SettingsFile};
        let appearance = crate::settings::sections()
            .iter()
            .find(|section| section.name == "Appearance")
            .expect("Appearance section");
        assert!(
            appearance
                .items
                .iter()
                .any(|item| { item.label == "Edge margin" && item.id == SettingId::EdgeMargin })
        );
        let older: SettingsFile = serde_json::from_str(r#"{"editor": {"mouse": false}}"#).unwrap();
        assert!(!older.editor.edge_margin);
        let on: SettingsFile =
            serde_json::from_str(r#"{"editor": {"edge_margin": true}}"#).unwrap();
        assert!(on.editor.edge_margin);
        // The first version of this setting was called `uniform_edge_rows`.
        let old_name: SettingsFile =
            serde_json::from_str(r#"{"editor": {"uniform_edge_rows": true}}"#).unwrap();
        assert!(old_name.editor.edge_margin);
        let saved = serde_json::to_string(&on).unwrap();
        assert!(saved.contains("\"edge_margin\":true"), "{saved}");
        assert!(!saved.contains("uniform_edge_rows"), "{saved}");
        // The four side sizes: 1 each by default, also for older settings files.
        let e = &older.editor;
        assert_eq!(
            [
                e.edge_margin_top,
                e.edge_margin_bottom,
                e.edge_margin_left,
                e.edge_margin_right
            ],
            [1, 1, 1, 1]
        );
        let sides: SettingsFile = serde_json::from_str(
            r#"{"editor": {"edge_margin": true, "edge_margin_top": 0, "edge_margin_left": 3}}"#,
        )
        .unwrap();
        assert_eq!(sides.editor.edge_margin_top, 0);
        assert_eq!(sides.editor.edge_margin_bottom, 1);
        assert_eq!(sides.editor.edge_margin_left, 3);
        assert_eq!(sides.editor.edge_margin_right, 1);
        // The four side rows follow Edge margin in Appearance, each 0 to 5.
        let labels: Vec<&str> = appearance.items.iter().map(|item| item.label).collect();
        let at = labels.iter().position(|l| *l == "Edge margin").unwrap();
        assert_eq!(
            &labels[at + 1..at + 5],
            [
                "Edge margin top",
                "Edge margin bottom",
                "Edge margin left",
                "Edge margin right"
            ]
        );
        assert_eq!(
            crate::settings::EditorPrefs::choice_names(SettingId::EdgeMarginLeft),
            ["0", "1", "2", "3", "4", "5"]
        );

        let mut app = App::new(Buffer::from_text("x\n"), None);
        assert!(!app.editor_prefs.edge_margin);
        app.run_command(crate::command::CommandId::EdgeMargin, None)
            .unwrap();
        assert!(app.editor_prefs.edge_margin);
        app.run_command(crate::command::CommandId::EdgeMargin, None)
            .unwrap();
        assert!(!app.editor_prefs.edge_margin);
    }

    #[test]
    fn show_hidden_is_a_files_row_saved_in_settings_json() {
        use crate::settings::{SettingId, SettingsFile};
        let files = crate::settings::sections()
            .iter()
            .find(|section| section.name == "Files")
            .expect("Files section");
        assert!(
            files
                .items
                .iter()
                .any(|item| item.label == "Show hidden files" && item.id == SettingId::ShowHidden)
        );
        let older: SettingsFile =
            serde_json::from_str(r#"{"files": {"final_newline": true}}"#).unwrap();
        assert!(
            !older.files.show_hidden,
            "an older file keeps dot files hidden"
        );
        let on: SettingsFile = serde_json::from_str(r#"{"files": {"show_hidden": true}}"#).unwrap();
        assert!(on.files.show_hidden);
        let text = serde_json::to_string(&on).unwrap();
        let back: SettingsFile = serde_json::from_str(&text).unwrap();
        assert_eq!(back, on);

        let mut prefs = crate::settings::FilePrefs::default();
        assert_eq!(prefs.choice_label(SettingId::ShowHidden), "Off");
        prefs.set_choice(SettingId::ShowHidden, 0);
        assert!(prefs.show_hidden);
        prefs.reset(SettingId::ShowHidden);
        assert!(!prefs.show_hidden);
    }

    #[test]
    fn hidden_settings_rows_are_skipped_and_a_vanished_row_settles() {
        use crate::settings::{Page, SettingId, sections};
        let mut app = App::new(Buffer::new(), None);
        app.ai.add_named("Lab").unwrap();
        let ai = sections().iter().position(|s| s.name == "AI").unwrap();
        let index = |id: SettingId| {
            sections()[ai]
                .items
                .iter()
                .position(|item| item.id == id)
                .unwrap()
        };
        let mut page = Page::new();
        page.section = ai;
        page.inside = true;
        page.row = index(SettingId::AiProviderDelete);
        app.settings = Some(page);
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        assert!(app.ai.active_named().is_none(), "{:?}", app.message);
        assert_eq!(
            app.settings.as_ref().unwrap().row,
            index(SettingId::AiProviderAdd),
            "Delete provider is gone; the highlight moves to the row above"
        );
        app.handle(SemanticAction::Settings(SettingsAction::Down));
        assert_eq!(
            app.settings.as_ref().unwrap().row,
            index(SettingId::AiClearRecent),
            "Down skips the named rows"
        );

        // Turning the assistant off leaves one row; the highlight lands on it.
        app.ai.enabled = false;
        app.handle(SemanticAction::Settings(SettingsAction::Up));
        assert_eq!(
            app.settings.as_ref().unwrap().row,
            index(SettingId::AiEnabled)
        );
        app.handle(SemanticAction::Settings(SettingsAction::Down));
        assert_eq!(
            app.settings.as_ref().unwrap().row,
            index(SettingId::AiEnabled)
        );
    }

    #[test]
    fn editor_tab_width_is_saved_and_delete_restores_it() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::from_text("ab"), None);
        app.load_appearance(&dir);
        app.settings = Some(crate::settings::Page::new());
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        app.handle(SemanticAction::Settings(SettingsAction::Down));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        assert_eq!(app.editor_prefs.tab_width, 8);
        app.buffer_mut().indent();
        assert_eq!(app.buffer().rope().to_string(), "        ab");
        finish_jobs(&mut app);
        let saved = std::fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(saved.contains("\"tab_width\": 8"), "{saved}");

        app.handle(SemanticAction::Settings(SettingsAction::Reset));
        assert_eq!(app.editor_prefs.tab_width, 4);
        finish_jobs(&mut app);
        let saved = std::fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(saved.contains("\"tab_width\": 4"), "{saved}");
        assert!(
            !saved.contains("\"keybindings\""),
            "default chords are not written: {saved}"
        );
    }

    #[test]
    fn explorer_rename_and_move_retarget_the_open_file() {
        let (dir, _guard) = temp_dir();
        let hello = dir.join("hello.rs");
        let src = dir.join("src");
        std::fs::write(&hello, "hi\n").unwrap();
        std::fs::create_dir(&src).unwrap();

        let mut src_entry = file_entry("src");
        src_entry.is_dir = true;
        let mut app = App::new(Buffer::from_text("hi\n"), Some(hello.clone()));
        focus_tree(
            &mut app,
            dir.clone(),
            vec![file_entry("hello.rs"), src_entry],
        );
        run(&mut app, "select");

        run(&mut app, "rename notes.rs");
        finish_jobs(&mut app);
        assert!(dir.join("notes.rs").is_file(), "renamed file should exist");
        assert!(!hello.exists());
        assert!(app.path().is_some_and(|path| path.ends_with("notes.rs")));
        assert!(
            app.message
                .as_deref()
                .is_some_and(|message| message.contains("Renamed") && message.contains("notes.rs")),
            "{:?}",
            app.message
        );
        assert_eq!(app.explorer.selected(), Some(Path::new("notes.rs")));

        run(&mut app, "move src");
        finish_jobs(&mut app);
        assert!(src.join("notes.rs").is_file());
        assert!(!dir.join("notes.rs").exists());
        assert!(app.path().is_some_and(|path| path.ends_with("notes.rs")));
        assert!(
            app.message
                .as_deref()
                .is_some_and(|message| message.contains("Moved")),
            "{:?}",
            app.message
        );
    }

    #[test]
    fn explorer_delete_confirms_and_keeps_unsaved_editor_text() {
        let (dir, _guard) = temp_dir();
        let hello = dir.join("hello.rs");
        std::fs::write(&hello, "hi\n").unwrap();
        let mut app = App::new(Buffer::from_text("hi\n"), Some(hello.clone()));
        focus_tree(&mut app, dir.clone(), vec![file_entry("hello.rs")]);
        run(&mut app, "select");

        app.handle(SemanticAction::InsertChar('!'));
        run(&mut app, "delete");
        assert!(
            app.message
                .as_deref()
                .is_some_and(|message| message.contains("unsaved")),
            "{:?}",
            app.message
        );
        assert!(hello.is_file());
        assert!(app.prompt.is_none());

        app.handle(SemanticAction::Undo);
        run(&mut app, "delete");
        assert_eq!(app.focus(), Focus::Prompt);
        assert!(app.prompt.as_ref().unwrap().message.contains("hello.rs"));
        app.handle(SemanticAction::Prompt(PromptAction::Cancel));
        assert_eq!(app.message.as_deref(), Some("Delete cancelled"));
        assert!(hello.is_file());
        assert_eq!(app.focus(), Focus::Sidebar);

        run(&mut app, "delete");
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('y')));
        finish_jobs(&mut app);
        assert!(!hello.exists());
        assert_eq!(app.buffer().rope().to_string(), "hi\n");
        assert!(app.is_dirty());
        assert!(
            app.message
                .as_deref()
                .is_some_and(|message| message.contains("Deleted")),
            "{:?}",
            app.message
        );
    }

    #[test]
    fn select_mode_marks_with_space_and_leaves_on_esc() {
        let mut app = App::new(Buffer::new(), None);
        focus_tree(
            &mut app,
            PathBuf::from("workspace"),
            vec![file_entry("a.rs"), file_entry("b.rs"), file_entry("c.rs")],
        );

        run(&mut app, "select");
        assert!(app.explorer.selecting);
        assert_eq!(app.focus(), Focus::Sidebar);
        assert_eq!(app.explorer.marked_count(), 0);

        app.handle(SemanticAction::Sidebar(SidebarAction::Mark));
        assert!(app.explorer.is_marked(Path::new("a.rs")));
        assert!(!app.explorer.is_marked(Path::new("b.rs")));

        app.handle(SemanticAction::Sidebar(SidebarAction::Down {
            extend: true,
        }));
        app.handle(SemanticAction::Sidebar(SidebarAction::Down {
            extend: true,
        }));
        assert!(app.explorer.is_covered(Path::new("b.rs")));
        assert!(app.explorer.is_covered(Path::new("c.rs")));
        assert!(!app.explorer.is_marked(Path::new("c.rs")));

        app.handle(SemanticAction::Sidebar(SidebarAction::Mark));
        assert!(app.explorer.is_marked(Path::new("a.rs")));
        assert!(app.explorer.is_marked(Path::new("b.rs")));
        assert!(app.explorer.is_marked(Path::new("c.rs")));
        assert!(!app.explorer.is_covered(Path::new("a.rs")));
        assert_eq!(app.explorer.targets().len(), 3);

        app.handle(SemanticAction::Sidebar(SidebarAction::FilterInsert(
            "x".into(),
        )));
        app.handle(SemanticAction::Sidebar(SidebarAction::ExitSelect));
        assert!(!app.explorer.selecting);
        assert_eq!(app.focus(), Focus::Sidebar);
        assert_eq!(app.explorer.filter, "x");
        assert_eq!(app.explorer.marked_count(), 0);
        assert!(!app.explorer.is_marked(Path::new("a.rs")));
        assert_eq!(app.message.as_deref(), Some("Exited FILE"));

        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        assert!(app.explorer.filter.is_empty());
        assert_eq!(app.focus(), Focus::Sidebar);

        run(&mut app, "delete");
        assert_eq!(app.message.as_deref(), Some("delete applies in FILE mode"));

        run(&mut app, "select");
        assert!(app.explorer.selecting);
        app.handle(SemanticAction::Sidebar(SidebarAction::Mark));
        app.handle(SemanticAction::OpenCommandBar);
        assert!(app.command_bar.as_ref().is_some_and(|bar| bar.files));
        app.command_bar = None;
        app.handle(SemanticAction::ToggleSidebar);
        assert!(!app.explorer.open);
        assert!(!app.explorer.selecting);
        assert_eq!(app.explorer.marked_count(), 0);
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("duckx-app-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn opened(path: &Path, text: &str) -> App {
        let mut app = App::new(Buffer::from_text(text), Some(path.to_path_buf()));
        let stamp = crate::services::encoding::file_stamp(path).unwrap();
        app.note_opened(TextEncoding::Utf8, stamp);
        app
    }

    #[test]
    fn a_clean_file_reloads_and_keeps_the_cursor_line() {
        let dir = Scratch::new();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        let mut app = opened(&path, "alpha\nbeta\n");
        app.buffer_mut().goto_line(1);

        std::fs::write(&path, "alpha\nBETA\ngamma\n").unwrap();
        app.watch_files();
        finish_jobs(&mut app);
        finish_jobs(&mut app);

        assert_eq!(app.buffer().rope().to_string(), "alpha\nBETA\ngamma\n");
        assert_eq!(app.buffer().cursor_line_char().0, 1);
        assert!(!app.is_dirty());
        assert_eq!(app.encoding_label(), "UTF-8");
    }

    #[test]
    fn a_dirty_file_asks_before_reload_and_keep_holds_the_text() {
        let dir = Scratch::new();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, "one\n").unwrap();
        let mut app = opened(&path, "one\n");
        app.handle(SemanticAction::InsertChar('!'));

        std::fs::write(&path, "two two\n").unwrap();
        app.watch_files();
        finish_jobs(&mut app);
        assert_eq!(app.focus(), Focus::Prompt);
        assert!(
            app.take_jobs()
                .iter()
                .all(|job| !matches!(job, Job::LoadFile { .. }))
        );

        app.handle(SemanticAction::Prompt(PromptAction::Cancel));
        assert_eq!(app.buffer().rope().to_string(), "!one\n");
        assert_eq!(app.message.as_deref(), Some("Kept the editor text"));

        app.watch_files();
        finish_jobs(&mut app);
        assert!(app.prompt.is_none());
        assert_eq!(app.buffer().rope().to_string(), "!one\n");
    }

    #[test]
    fn encoding_is_what_the_next_save_writes() {
        let dir = Scratch::new();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, "hi\n").unwrap();
        let mut app = opened(&path, "hi\n");
        run(&mut app, "encoding utf-16le");
        assert_eq!(app.encoding_label(), "UTF-16 LE");

        app.handle(SemanticAction::Save);
        finish_jobs(&mut app);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let decoded = crate::services::encoding::read_auto(&path).unwrap();
        assert_eq!(decoded.text, "hi\n");
        assert_eq!(decoded.encoding, TextEncoding::Utf16Le);
    }

    #[test]
    fn reload_with_an_encoding_reads_bytes_that_are_not_utf8() {
        let dir = Scratch::new();
        let path = dir.path().join("thai.txt");
        std::fs::write(&path, [0xA1]).unwrap();
        let mut app = App::new(Buffer::new(), Some(path.clone()));
        app.mark_unreadable("Cannot open".into());

        run(&mut app, "reload windows-874");
        finish_jobs(&mut app);
        assert_eq!(app.buffer().rope().to_string(), "ก");
        assert_eq!(app.encoding_label(), "Windows-874");
        assert!(!app.is_dirty());
    }

    #[test]
    fn a_character_the_encoding_cannot_store_is_not_written() {
        let dir = Scratch::new();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, "hi\n").unwrap();
        let mut app = opened(&path, "hi\n");
        run(&mut app, "encoding windows-874");
        app.handle(SemanticAction::InsertChar('🙂'));
        app.handle(SemanticAction::Save);
        finish_jobs(&mut app);
        assert_eq!(std::fs::read(&path).unwrap(), b"hi\n");
        assert!(
            app.message
                .as_deref()
                .is_some_and(|message| message.contains("cannot represent")),
            "{:?}",
            app.message
        );
        assert!(app.is_dirty());
    }

    fn leaf_session(root: &Path, file: &str) -> crate::session::Session {
        crate::session::Session {
            version: crate::session::VERSION,
            root: root.to_path_buf(),
            sidebar: crate::session::Sidebar {
                open: true,
                width: 30,
                expanded: Vec::new(),
            },
            sidebar_focused: false,
            layout: crate::session::SessionLayout::Leaf {
                selected: true,
                active: 0,
                tabs: vec![crate::session::SessionTab {
                    path: file.to_string(),
                    line: 0,
                    col: 0,
                }],
            },
        }
    }

    #[test]
    fn workspace_opens_the_saved_folder_and_drops_the_old_tree() {
        let (left, _left_guard) = temp_dir();
        let (right, _right_guard) = temp_dir();
        std::fs::write(right.join("note.txt"), "from the other folder\n").unwrap();
        let mut app = App::new(Buffer::from_text("here\n"), None);
        app.explorer = Explorer::new(left.clone());
        app.explorer.open = true;
        app.sessions.push(leaf_session(&right, "note.txt"));

        run(&mut app, &format!("workspace {}", right.display()));
        assert_eq!(app.explorer.root, std::path::absolute(&right).unwrap());
        let opened = app.message.clone();
        assert!(
            opened
                .as_deref()
                .is_some_and(|message| message.starts_with("Opened ")),
            "{opened:?}"
        );
        assert!(crate::session::same_directory(&app.sessions[0].root, &left));

        let requests = app.take_lsp_requests();
        assert!(matches!(
            requests.first(),
            Some(crate::lsp::LspRequest::Reset)
        ));
        app.handle_lsp(crate::lsp::LspEvent::Notice("rust-analyzer stopped".into()));
        assert_eq!(app.message, opened);
        app.handle_lsp(crate::lsp::LspEvent::ResetDone);

        app.handle_event(AppEvent::TreeScanned {
            root: left,
            entries: vec![file_entry("secret.txt")],
        });
        assert!(
            app.explorer
                .entries()
                .iter()
                .all(|entry| entry.name != "secret.txt")
        );

        finish_jobs(&mut app);
        assert_eq!(app.buffer().rope().to_string(), "from the other folder\n");
    }

    #[test]
    fn workspace_asks_before_discarding_unsaved_edits() {
        let (left, _left_guard) = temp_dir();
        let (right, _right_guard) = temp_dir();
        let mut app = App::new(Buffer::from_text("old\n"), None);
        app.explorer = Explorer::new(left.clone());
        app.handle(SemanticAction::InsertChar('!'));

        run(&mut app, &format!("workspace {}", right.display()));
        assert_eq!(app.focus(), Focus::Prompt);
        assert_eq!(app.explorer.root, left);
        app.handle(SemanticAction::Prompt(PromptAction::Cancel));
        assert_eq!(app.explorer.root, left);
        assert!(app.is_dirty());
        assert_eq!(app.buffer().rope().to_string(), "!old\n");

        run(&mut app, &format!("workspace {}", right.display()));
        app.handle(SemanticAction::Prompt(PromptAction::Accelerator('n')));
        assert_eq!(app.explorer.root, std::path::absolute(&right).unwrap());
        assert_eq!(app.buffer().rope().to_string(), "");
    }

    #[test]
    fn workspace_rejects_the_current_folder_and_a_missing_path() {
        let (left, _left_guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(left.clone());

        run(&mut app, &format!("workspace {}", left.display()));
        assert_eq!(app.message.as_deref(), Some("Already here"));
        assert_eq!(app.explorer.root, left);

        run(&mut app, "workspace missing-folder");
        assert!(
            app.message
                .as_deref()
                .is_some_and(|message| message.starts_with("Not a folder")),
            "{:?}",
            app.message
        );
        assert_eq!(app.explorer.root, left);

        let child = left.join("child");
        std::fs::create_dir(&child).unwrap();
        run(&mut app, "workspace child");
        assert_eq!(app.explorer.root, std::path::absolute(&child).unwrap());
    }

    #[test]
    fn workspace_lists_saved_folders_and_writes_the_one_being_left() {
        let (left, _left_guard) = temp_dir();
        let (right, _right_guard) = temp_dir();
        let (config, _config_guard) = temp_dir();
        std::fs::write(left.join("stay.txt"), "stay\n").unwrap();
        let mut app = App::new(Buffer::from_text("stay\n"), Some(left.join("stay.txt")));
        app.explorer = Explorer::new(left.clone());
        app.load_appearance(&config);
        app.sessions.push(leaf_session(&right, "note.txt"));

        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "workspace");
        bar(&mut app, CommandBarAction::Submit);
        assert_eq!(
            app.command_bar.as_ref().map(|bar| bar.input.as_str()),
            Some("workspace ")
        );
        let choices = app.workspace_choices().unwrap();
        assert_eq!(choices, vec![right.display().to_string()]);
        bar(&mut app, CommandBarAction::Submit);

        assert_eq!(app.explorer.root, std::path::absolute(&right).unwrap());
        let saved = app.take_jobs().into_iter().find_map(|job| match job {
            Job::SaveSession { path, session } => Some((path, session)),
            _ => None,
        });
        let (path, session) = saved.expect("session write");
        assert!(crate::session::same_directory(&session.root, &left));
        app.handle_event(crate::jobs::run(Job::SaveSession { path, session }));
        let text = std::fs::read_to_string(config.join("session.json")).unwrap();
        assert!(text.contains("stay.txt"), "{text}");
    }

    #[test]
    fn workspace_drops_the_old_file_and_a_late_load_cannot_bring_it_back() {
        let (left, _left_guard) = temp_dir();
        let (right, _right_guard) = temp_dir();
        std::fs::write(right.join("here.txt"), "new folder\n").unwrap();
        let old = left.join("AGENTS.md");
        std::fs::write(&old, "from the first folder\n").unwrap();
        let mut app = opened(&old, "from the first folder\n");
        app.explorer = Explorer::new(left);
        let tab_id = app.active_tab_id();

        run(&mut app, &format!("workspace {}", right.display()));
        assert!(app.path().is_none(), "{:?}", app.path());
        assert_eq!(app.buffer().rope().to_string(), "");

        app.handle_event(AppEvent::FileLoaded {
            editor_id: crate::layout::EditorId(0),
            tab_id,
            path: old.clone(),
            generation: 0,
            kind: crate::jobs::LoadKind::Open {
                encoding: None,
                place: None,
                focus: true,
            },
            result: Ok(crate::services::encoding::Decoded {
                text: "from the first folder\n".to_string(),
                encoding: TextEncoding::Utf8,
                stamp: crate::services::encoding::FileStamp {
                    modified: std::time::SystemTime::UNIX_EPOCH,
                    len: 0,
                },
            }),
        });
        assert!(app.path().is_none(), "{:?}", app.path());
        assert_eq!(app.buffer().rope().to_string(), "");

        run(&mut app, "save note.txt");
        let saved = app.take_jobs().into_iter().find_map(|job| match job {
            Job::SaveFile { path, .. } => Some(path),
            _ => None,
        });
        assert_eq!(
            saved.as_deref().and_then(|path| path.parent()),
            Some(std::path::absolute(&right).unwrap().as_path())
        );
    }

    fn dir_entry(path: &str) -> crate::explorer::FileEntry {
        let mut entry = file_entry(path);
        entry.is_dir = true;
        entry
    }

    /// Runs the queued create job, the tree scan it queues, and the file load.
    fn settle(app: &mut App) {
        for _ in 0..4 {
            finish_jobs(app);
        }
    }

    #[test]
    fn new_file_from_the_editor_makes_nested_folders_and_opens_the_file() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(dir.clone());

        run(&mut app, "new-file /images/images.rs");
        settle(&mut app);
        let made = dir.join("images").join("images.rs");
        assert!(made.is_file(), "{:?}", app.message);
        assert_eq!(std::fs::read(&made).unwrap(), b"");
        assert_eq!(app.path(), Some(made.as_path()));
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.recent_command, Some(CommandId::NewFile));

        run(&mut app, "new-file images\\more\\b.rs");
        settle(&mut app);
        let made = dir.join("images").join("more").join("b.rs");
        assert!(made.is_file(), "{:?}", app.message);
        assert_eq!(app.path(), Some(made.as_path()));
    }

    #[test]
    fn new_file_without_a_path_waits_for_one() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(dir.clone());
        run(&mut app, "new-file");
        let bar = app.command_bar.as_ref().expect("bar stays open");
        assert_eq!(bar.input, "new-file ");
        assert_eq!(bar.prompted, Some(CommandId::NewFile));
        assert!(app.take_jobs().is_empty());
    }

    #[test]
    fn explorer_new_file_and_new_folder_use_the_focused_folder_without_file_mode() {
        let (dir, _guard) = temp_dir();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("lib.rs"), "").unwrap();
        std::fs::create_dir_all(dir.join("images")).unwrap();
        let mut app = App::new(Buffer::new(), None);
        focus_tree(
            &mut app,
            dir.clone(),
            vec![
                dir_entry("images"),
                dir_entry("src"),
                file_entry("src/lib.rs"),
            ],
        );
        assert!(!app.explorer.selecting);

        assert!(app.explorer.reveal_entry(Path::new("src")));
        run(&mut app, "new-file images.rs");
        settle(&mut app);
        assert!(
            dir.join("src").join("images.rs").is_file(),
            "{:?}",
            app.message
        );
        assert_eq!(
            app.path(),
            Some(dir.join("src").join("images.rs").as_path())
        );

        focus_tree(
            &mut app,
            dir.clone(),
            vec![
                dir_entry("images"),
                dir_entry("src"),
                file_entry("src/lib.rs"),
            ],
        );
        assert!(app.explorer.reveal_entry(&Path::new("src").join("lib.rs")));
        run(&mut app, "new-file nested/x.rs");
        settle(&mut app);
        assert!(
            dir.join("src").join("nested").join("x.rs").is_file(),
            "{:?}",
            app.message
        );

        focus_tree(
            &mut app,
            dir.clone(),
            vec![dir_entry("images"), dir_entry("src")],
        );
        assert!(app.explorer.reveal_entry(Path::new("images")));
        run(&mut app, "new-folder dogs");
        settle(&mut app);
        assert!(
            dir.join("images").join("dogs").is_dir(),
            "{:?}",
            app.message
        );
        assert!(!app.explorer.selecting);
        assert_eq!(app.recent_explorer, Some(CommandId::NewFolder));
        assert_eq!(
            app.explorer.selected(),
            Some(Path::new("images").join("dogs").as_path())
        );
        assert!(app.explorer.focused);

        assert!(app.explorer.reveal_entry(Path::new("src")));
        run(&mut app, "new-folder /images/cats/small");
        settle(&mut app);
        assert!(
            dir.join("images").join("cats").join("small").is_dir(),
            "{:?}",
            app.message
        );
        assert!(!dir.join("src").join("images").exists());

        assert!(app.explorer.reveal_entry(Path::new("src")));
        run(&mut app, "new-file \\top.rs");
        settle(&mut app);
        assert!(dir.join("top.rs").is_file(), "{:?}", app.message);
        assert!(!dir.join("src").join("top.rs").exists());
    }

    #[test]
    fn new_file_and_new_folder_refuse_existing_and_outside_paths() {
        let (dir, _guard) = temp_dir();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("lib.rs"), "keep").unwrap();
        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(dir.clone());

        run(&mut app, "new-file src/lib.rs");
        assert_eq!(app.message.as_deref(), Some("src/lib.rs already exists"));
        assert!(app.take_jobs().is_empty());
        assert_eq!(
            std::fs::read(dir.join("src").join("lib.rs")).unwrap(),
            b"keep"
        );

        run(&mut app, "new-file /src");
        assert_eq!(app.message.as_deref(), Some("src already exists"));

        run(&mut app, "new-file ../escape.rs");
        assert_eq!(
            app.message.as_deref(),
            Some("That path is outside the workspace")
        );
        run(&mut app, "new-file /src/../../escape.rs");
        assert_eq!(
            app.message.as_deref(),
            Some("That path is outside the workspace")
        );
        assert!(app.take_jobs().is_empty());
        assert!(!dir.parent().unwrap().join("escape.rs").exists());

        focus_tree(&mut app, dir.clone(), vec![dir_entry("src")]);
        assert!(app.explorer.reveal_entry(Path::new("src")));
        run(&mut app, "new-folder /src");
        assert_eq!(app.message.as_deref(), Some("src already exists"));
        run(&mut app, "new-folder ../../out");
        assert_eq!(
            app.message.as_deref(),
            Some("That path is outside the workspace")
        );
        assert!(app.take_jobs().is_empty());
    }

    #[test]
    fn new_folder_is_explorer_only_and_creation_needs_a_workspace() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(dir.clone());
        run(&mut app, "new-folder dogs");
        assert_eq!(
            app.message.as_deref(),
            Some("new-folder applies to the explorer")
        );
        assert!(app.run_command(CommandId::NewFolder, Some("dogs")).is_err());
        assert!(!dir.join("dogs").exists());

        app.explorer = Explorer::new(dir.join("missing"));
        assert_eq!(
            app.run_command(CommandId::NewFile, Some("a.rs")),
            Err("No workspace folder is open".to_string())
        );
        assert!(app.take_jobs().is_empty());
    }

    #[test]
    fn new_entry_paths_treat_a_leading_slash_as_the_workspace_root() {
        let base = Path::new("src").join("ui");
        assert_eq!(
            new_entry_rel(&base, "/images/dogs", true).unwrap(),
            Path::new("images").join("dogs")
        );
        assert_eq!(
            new_entry_rel(&base, "\\images\\dogs", true).unwrap(),
            Path::new("images").join("dogs")
        );
        assert_eq!(
            new_entry_rel(&base, "images/images.rs", false).unwrap(),
            base.join("images").join("images.rs")
        );
        assert_eq!(
            new_entry_rel(&base, "../x.rs", false).unwrap(),
            Path::new("src").join("x.rs")
        );
        assert_eq!(
            new_entry_rel(&base, "./a//b/", true).unwrap(),
            base.join("a").join("b")
        );
        assert!(new_entry_rel(&base, "../../../x.rs", false).is_err());
        assert!(new_entry_rel(&base, "/", true).is_err());
        assert!(new_entry_rel(&base, "", false).is_err());
        assert!(new_entry_rel(&base, "dir/", false).is_err());
    }

    #[test]
    fn new_entry_hints_complete_folders_from_the_focused_folder_or_root() {
        let (dir, _guard) = temp_dir();
        let mut app = App::new(Buffer::new(), None);
        focus_tree(
            &mut app,
            dir.clone(),
            vec![dir_entry("src"), dir_entry("src/ui"), dir_entry("images")],
        );
        assert!(app.explorer.reveal_entry(Path::new("src")));
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "new-folder u");
        assert_eq!(app.argument_ghost().as_deref(), Some("i"));
        app.command_bar = None;
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "new-file /im");
        assert_eq!(app.argument_ghost().as_deref(), Some("ages"));
        bar(&mut app, CommandBarAction::AcceptHint);
        assert_eq!(
            app.command_bar.as_ref().map(|bar| bar.input.as_str()),
            Some("new-file /images")
        );
    }

    fn markdown_app(text: &str) -> App {
        App::new(Buffer::from_text(text), Some(PathBuf::from("README.md")))
    }

    fn leaf_ids(layout: &Layout) -> Vec<EditorId> {
        match layout {
            Layout::Leaf(id) => vec![*id],
            Layout::Split { first, second, .. } => {
                let mut ids = leaf_ids(first);
                ids.extend(leaf_ids(second));
                ids
            }
        }
    }

    #[test]
    fn preview_needs_a_markdown_file_and_a_side() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), Some("main.rs".into()));
        run(&mut app, "preview split-right");
        assert_eq!(
            app.message.as_deref(),
            Some("preview works on Markdown (.md) files")
        );
        assert!(app.previews().is_empty());
        assert_eq!(leaf_ids(app.layout()).len(), 1);
        run(&mut app, "preview");
        assert!(app.preview_picker().is_none(), "no popup for non-Markdown");
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(
            app.message.as_deref(),
            Some("preview works on Markdown (.md) files")
        );

        let mut app = markdown_app("# Header\n");
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "preview split-r");
        assert_eq!(app.argument_ghost().as_deref(), Some("ight"));
        app.command_bar = None;
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "preview split-l");
        assert_eq!(app.argument_ghost().as_deref(), Some("eft"));
        app.command_bar = None;

        run(&mut app, "preview sideways");
        assert!(
            app.message
                .as_deref()
                .is_some_and(|m| m.contains("split-left")),
            "{:?}",
            app.message
        );
        assert!(app.previews().is_empty());

        let mut app = App::new(Buffer::from_text("x\n"), Some("notes.markdown".into()));
        run(&mut app, "preview right");
        assert_eq!(app.previews().len(), 1);
    }

    fn pick(app: &mut App, action: crate::action::PreviewSideAction) {
        app.handle(SemanticAction::PreviewSide(action));
    }

    #[test]
    fn bare_preview_opens_the_side_picker_and_each_arrow_opens_that_side() {
        use crate::action::{PreviewSideAction, Side};
        for (side, axis, preview_first) in [
            (Side::Up, Axis::Vertical, true),
            (Side::Down, Axis::Vertical, false),
            (Side::Left, Axis::Horizontal, true),
            (Side::Right, Axis::Horizontal, false),
        ] {
            let mut app = markdown_app("# Header\n");
            let source = app.active_id();
            run(&mut app, "preview");
            assert!(app.command_bar.is_none(), "no typed argument is needed");
            assert_eq!(app.focus(), Focus::PreviewSide);
            assert!(app.previews().is_empty());

            pick(&mut app, PreviewSideAction::Choose(side));
            assert!(app.preview_picker().is_none());
            assert_eq!(app.focus(), Focus::Editor);
            assert_eq!(app.active_id(), source, "focus stays on the source");
            assert_eq!(app.previews().len(), 1);
            let preview = app.previews()[0].pane;
            assert_eq!(app.previews()[0].side, side);
            let (first, second) = if preview_first {
                (preview, source)
            } else {
                (source, preview)
            };
            assert_eq!(
                app.layout(),
                &Layout::Split {
                    axis,
                    first: Box::new(Layout::Leaf(first)),
                    second: Box::new(Layout::Leaf(second)),
                },
                "{side:?}"
            );
        }
    }

    #[test]
    fn the_side_picker_cancels_with_esc_and_enter_takes_the_highlight() {
        use crate::action::{PreviewSideAction, Side};
        let mut app = markdown_app("# Header\n");
        run(&mut app, "preview");
        assert_eq!(app.preview_picker().unwrap().selected, Side::Right);
        pick(&mut app, PreviewSideAction::Cancel);
        assert!(app.preview_picker().is_none());
        assert!(app.previews().is_empty());
        assert_eq!(leaf_ids(app.layout()).len(), 1);
        assert_eq!(app.focus(), Focus::Editor);

        run(&mut app, "preview");
        pick(&mut app, PreviewSideAction::Next);
        assert_eq!(app.preview_picker().unwrap().selected, Side::Up);
        pick(&mut app, PreviewSideAction::Prev);
        pick(&mut app, PreviewSideAction::Prev);
        assert_eq!(app.preview_picker().unwrap().selected, Side::Left);
        pick(&mut app, PreviewSideAction::Confirm);
        assert_eq!(app.previews().len(), 1);
        assert_eq!(app.previews()[0].side, Side::Left);

        run(&mut app, "preview");
        assert_eq!(
            app.preview_picker().unwrap().selected,
            Side::Left,
            "the picker starts on the last side"
        );
        pick(&mut app, PreviewSideAction::Choose(Side::Up));
        assert_eq!(app.previews().len(), 1, "moved, not stacked");
        assert_eq!(app.previews()[0].side, Side::Up);
        assert_eq!(leaf_ids(app.layout()).len(), 2);

        run(&mut app, "preview split-up");
        assert_eq!(app.message.as_deref(), Some("Preview is already open"));
        run(&mut app, "preview split-left");
        assert_eq!(app.previews()[0].side, Side::Left);
        run(&mut app, "preview up");
        assert_eq!(app.previews()[0].side, Side::Up);
        assert_eq!(leaf_ids(app.layout()).len(), 2);
    }

    #[test]
    fn side_picker_keys_route_arrows_enter_tab_and_esc() {
        use crate::action::{PreviewSideAction, Side};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let route = |code| {
            crate::input::route(
                &Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
                Focus::PreviewSide,
                false,
            )
        };
        for (code, side) in [
            (KeyCode::Up, Side::Up),
            (KeyCode::Down, Side::Down),
            (KeyCode::Left, Side::Left),
            (KeyCode::Right, Side::Right),
        ] {
            assert_eq!(
                route(code),
                Some(SemanticAction::PreviewSide(PreviewSideAction::Choose(side)))
            );
        }
        assert_eq!(
            route(KeyCode::Esc),
            Some(SemanticAction::PreviewSide(PreviewSideAction::Cancel))
        );
        assert_eq!(
            route(KeyCode::Enter),
            Some(SemanticAction::PreviewSide(PreviewSideAction::Confirm))
        );
        assert_eq!(route(KeyCode::Char('x')), None);
    }

    #[test]
    fn preview_opens_right_or_down_keeps_focus_and_never_stacks() {
        let mut app = markdown_app("# Header\n");
        let source = app.active_id();
        run(&mut app, "preview split-right");
        assert_eq!(app.previews().len(), 1);
        let preview = app.previews()[0].pane;
        assert_eq!(
            app.layout(),
            &Layout::Split {
                axis: Axis::Horizontal,
                first: Box::new(Layout::Leaf(source)),
                second: Box::new(Layout::Leaf(preview)),
            }
        );
        assert_eq!(app.active_id(), source);
        assert_eq!(app.focus(), Focus::Editor);
        assert!(!app.preview_focused());

        run(&mut app, "preview split-right");
        assert_eq!(app.previews().len(), 1);
        assert_eq!(app.previews()[0].pane, preview);
        assert_eq!(app.message.as_deref(), Some("Preview is already open"));

        run(&mut app, "preview split-down");
        assert_eq!(app.previews().len(), 1);
        let moved = app.previews()[0].pane;
        assert_eq!(
            app.layout(),
            &Layout::Split {
                axis: Axis::Vertical,
                first: Box::new(Layout::Leaf(source)),
                second: Box::new(Layout::Leaf(moved)),
            }
        );
        assert_eq!(app.active_id(), source);
        assert_eq!(app.editors.len(), 2);

        let root = std::env::temp_dir();
        assert!(matches!(
            app.snapshot_layout(&app.layout, &root),
            crate::session::SessionLayout::Leaf { .. }
        ));
    }

    #[test]
    fn the_preview_is_read_only_and_scrolls() {
        let text: String = (1..=40).map(|n| format!("line {n}\n\n")).collect();
        let mut app = markdown_app(&text);
        run(&mut app, "preview split-right");
        let preview = app.previews()[0].pane;
        app.resize_panes(&[(preview, 30, 12)]);
        app.handle(SemanticAction::FocusAdjacent(
            crate::action::PaneDirection::Right,
        ));
        assert_eq!(app.active_id(), preview);
        assert!(app.preview_focused());
        app.take_jobs();

        app.handle(SemanticAction::InsertChar('x'));
        assert_eq!(app.message.as_deref(), Some("The preview is read-only"));
        app.handle(SemanticAction::InsertNewline);
        app.handle(SemanticAction::Paste);
        app.handle(SemanticAction::Undo);
        app.handle(SemanticAction::Save);
        assert!(
            app.message
                .as_deref()
                .is_some_and(|m| m.contains("read-only")),
            "{:?}",
            app.message
        );
        assert!(
            !app.take_jobs()
                .iter()
                .any(|job| matches!(job, Job::SaveFile { .. }))
        );
        assert!(!app.editor(preview).tab().dirty);
        assert_eq!(app.editor(preview).tab().buffer.rope().len_chars(), 0);
        run(&mut app, "goto 3");
        assert_eq!(app.message.as_deref(), Some("The preview is read-only"));
        run(&mut app, "save");
        assert_eq!(app.message.as_deref(), Some("The preview is read-only"));

        app.handle(SemanticAction::Move {
            movement: Movement::Down,
            extend: false,
        });
        assert_eq!(app.preview(preview).unwrap().scroll, 1);
        app.handle(SemanticAction::PageDown { extend: false });
        assert_eq!(app.preview(preview).unwrap().scroll, 11);
        app.handle(SemanticAction::Move {
            movement: Movement::DocumentEnd,
            extend: false,
        });
        let rows = crate::markdown::render(&text, 26, &app.markdown_styles()).len();
        assert_eq!(app.preview(preview).unwrap().scroll, rows - 10);
        app.handle(SemanticAction::Move {
            movement: Movement::DocumentStart,
            extend: false,
        });
        assert_eq!(app.preview(preview).unwrap().scroll, 0);

        let source_text = app
            .editor(first_leaf(app.layout()))
            .tab()
            .buffer
            .rope()
            .to_string();
        assert_eq!(source_text, text);
    }

    #[test]
    fn closing_the_source_closes_its_preview_and_close_on_the_preview_keeps_the_source() {
        let mut app = markdown_app("# Header\n");
        let source = app.active_id();
        run(&mut app, "preview split-right");
        app.handle(SemanticAction::FocusAdjacent(
            crate::action::PaneDirection::Right,
        ));
        run(&mut app, "close");
        assert!(app.previews().is_empty());
        assert_eq!(app.layout(), &Layout::Leaf(source));
        assert_eq!(app.active_id(), source);
        assert!(app.path().is_some_and(|path| path.ends_with("README.md")));

        run(&mut app, "preview split-down");
        assert_eq!(app.previews().len(), 1);
        run(&mut app, "close");
        assert!(app.previews().is_empty());
        assert_eq!(leaf_ids(app.layout()).len(), 1);
        assert_eq!(app.path(), None);
    }

    #[test]
    fn preview_lines_are_cached_until_the_text_width_or_theme_changes() {
        let mut app = markdown_app("# Header\n\n| a | b |\n| - | - |\n| 1 | 2 |\n");
        run(&mut app, "preview split-right");
        let pane = app.previews()[0].pane;
        let first = app.preview_lines(pane, 30).unwrap();
        assert_eq!(app.preview_render_count(), 1);
        for _ in 0..5 {
            let again = app.preview_lines(pane, 30).unwrap();
            assert!(
                std::rc::Rc::ptr_eq(&first, &again),
                "frames reuse the render"
            );
        }
        assert_eq!(app.preview_render_count(), 1);

        app.preview_lines(pane, 20).unwrap();
        assert_eq!(app.preview_render_count(), 2, "a new width renders again");
        app.preview_lines(pane, 30).unwrap();
        assert_eq!(app.preview_render_count(), 2, "both widths stay cached");

        app.handle(SemanticAction::Move {
            movement: Movement::DocumentEnd,
            extend: false,
        });
        app.handle(SemanticAction::InsertChar('x'));
        let edited = app.preview_lines(pane, 30).unwrap();
        assert_eq!(app.preview_render_count(), 3, "an edit renders again");
        assert!(
            edited.iter().any(|line| line.to_string().contains('x')),
            "live edit shows"
        );
    }

    #[test]
    fn preview_follows_its_window_to_another_markdown_tab() {
        let (dir, _guard) = temp_dir();
        let readme = dir.join("README.md");
        let notes = dir.join("notes.md");
        let code = dir.join("main.rs");
        std::fs::write(&readme, "# Readme\n").unwrap();
        std::fs::write(&notes, "# Notes\n").unwrap();
        std::fs::write(&code, "fn main() {}\n").unwrap();
        let mut app = App::new(Buffer::from_text("# Readme\n"), Some(readme.clone()));
        app.explorer = Explorer::new(dir.clone());
        run(&mut app, "preview split-right");
        let pane = app.previews()[0].pane;
        let title = |app: &App| app.preview_source(pane).unwrap().1;
        assert!(title(&app).contains("README.md"));

        app.open_path(notes.clone());
        finish_jobs(&mut app);
        assert_eq!(app.previews().len(), 1);
        assert!(title(&app).contains("notes.md"), "{}", title(&app));
        let lines = app.preview_lines(pane, 30).unwrap();
        assert_eq!(lines[0].to_string(), "Notes");

        app.open_path(code.clone());
        finish_jobs(&mut app);
        assert!(
            title(&app).contains("notes.md"),
            "a non-Markdown tab leaves the preview on the last Markdown file"
        );

        app.handle(SemanticAction::CycleTab { next: false });
        app.handle(SemanticAction::CycleTab { next: false });
        assert_eq!(app.path(), Some(readme.as_path()));
        assert!(title(&app).contains("README.md"), "{}", title(&app));
    }

    #[test]
    fn closing_one_tab_of_several_drops_only_that_tabs_preview() {
        let (dir, _guard) = temp_dir();
        let readme = dir.join("README.md");
        let notes = dir.join("notes.md");
        std::fs::write(&readme, "# Readme\n").unwrap();
        std::fs::write(&notes, "# Notes\n").unwrap();
        let mut app = App::new(Buffer::from_text("# Readme\n"), Some(readme.clone()));
        app.explorer = Explorer::new(dir.clone());
        run(&mut app, "preview split-right");
        let preview = app.previews()[0].pane;

        app.handle(SemanticAction::FocusAdjacent(
            crate::action::PaneDirection::Right,
        ));
        app.open_path(notes.clone());
        finish_jobs(&mut app);
        assert_eq!(
            app.editor(preview).tabs().len(),
            1,
            "files never open in a preview"
        );
        assert_eq!(app.path(), Some(notes.as_path()));
        assert_eq!(app.previews().len(), 1);

        run(&mut app, "close");
        assert_eq!(
            app.previews().len(),
            1,
            "closing notes.md keeps README.md's preview"
        );
        assert_eq!(app.path(), Some(readme.as_path()));
        run(&mut app, "close");
        assert!(app.previews().is_empty());
    }

    fn clip(app: &mut App) -> String {
        app.clipboard.get_text().unwrap_or_default()
    }

    fn native(path: &Path) -> String {
        crate::agent::strip_verbatim(&std::path::absolute(path).unwrap())
            .display()
            .to_string()
    }

    #[test]
    fn copy_commands_use_the_focused_tab_file() {
        let (dir, _guard) = temp_dir();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        let file = dir.join("docs").join("ARCHITECTURE.md");
        std::fs::write(&file, "# Header\n").unwrap();
        let mut app = App::new(Buffer::from_text("# Header\n"), Some(file.clone()));
        app.explorer = Explorer::new(dir.clone());

        run(&mut app, "copy-name");
        assert_eq!(clip(&mut app), "ARCHITECTURE.md");
        assert_eq!(app.message.as_deref(), Some("Copied ARCHITECTURE.md"));
        assert_eq!(app.recent_command, Some(CommandId::CopyName));

        run(&mut app, "copy-path");
        assert_eq!(clip(&mut app), native(&file));
        assert!(!clip(&mut app).starts_with(r"\\?\"));

        run(&mut app, "copy-relative-path");
        assert_eq!(clip(&mut app), "docs/ARCHITECTURE.md");
        assert_eq!(app.message.as_deref(), Some("Copied docs/ARCHITECTURE.md"));
        assert_eq!(app.buffer().rope().to_string(), "# Header\n");
    }

    #[test]
    fn copy_commands_use_the_focused_explorer_row_without_file_mode() {
        let (dir, _guard) = temp_dir();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs").join("ARCHITECTURE.md"), "").unwrap();
        let mut app = App::new(Buffer::new(), None);
        focus_tree(
            &mut app,
            dir.clone(),
            vec![dir_entry("docs"), file_entry("docs/ARCHITECTURE.md")],
        );
        assert!(!app.explorer.selecting);

        assert!(app.explorer.reveal_entry(Path::new("docs")));
        run(&mut app, "copy-name");
        assert_eq!(clip(&mut app), "docs");
        run(&mut app, "copy-relative-path");
        assert_eq!(clip(&mut app), "docs");
        run(&mut app, "copy-path");
        assert_eq!(clip(&mut app), native(&dir.join("docs")));
        assert_eq!(app.recent_explorer, Some(CommandId::CopyPath));
        assert!(app.explorer.focused);

        assert!(
            app.explorer
                .reveal_entry(&Path::new("docs").join("ARCHITECTURE.md"))
        );
        run(&mut app, "copy-relative-path");
        assert_eq!(clip(&mut app), "docs/ARCHITECTURE.md");
        run(&mut app, "copy-name");
        assert_eq!(clip(&mut app), "ARCHITECTURE.md");
    }

    #[test]
    fn copy_commands_refuse_untitled_buffers_and_relative_paths_outside_the_workspace() {
        let mut app = App::new(Buffer::from_text("draft"), None);
        app.clipboard.set_text("before".to_string()).unwrap();
        for command in ["copy-name", "copy-path", "copy-relative-path"] {
            run(&mut app, command);
            assert_eq!(
                app.message.as_deref(),
                Some("This buffer has no file yet; save it first"),
                "{command}"
            );
        }
        assert_eq!(clip(&mut app), "before");

        let (dir, _guard) = temp_dir();
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        let file = dir.join("ARCHITECTURE.md");
        std::fs::write(&file, "").unwrap();
        let mut app = App::new(Buffer::new(), Some(file.clone()));
        app.explorer = Explorer::new(dir.join("inner"));
        run(&mut app, "copy-relative-path");
        assert_eq!(
            app.message.as_deref(),
            Some("ARCHITECTURE.md is outside the workspace")
        );
        run(&mut app, "copy-name");
        assert_eq!(clip(&mut app), "ARCHITECTURE.md");
        run(&mut app, "copy-path");
        assert_eq!(clip(&mut app), native(&file));

        let mut app = App::new(Buffer::new(), None);
        focus_tree(&mut app, dir.clone(), Vec::new());
        run(&mut app, "copy-name");
        assert_eq!(
            app.message.as_deref(),
            Some("Nothing selected in the explorer")
        );
    }

    #[test]
    fn copy_commands_in_a_focused_preview_use_its_source_file() {
        let (dir, _guard) = temp_dir();
        let file = dir.join("README.md");
        std::fs::write(&file, "# Readme\n").unwrap();
        let mut app = App::new(Buffer::from_text("# Readme\n"), Some(file.clone()));
        app.explorer = Explorer::new(dir.clone());
        run(&mut app, "preview split-right");
        app.handle(SemanticAction::FocusAdjacent(
            crate::action::PaneDirection::Right,
        ));
        assert!(app.preview_focused());
        run(&mut app, "copy-relative-path");
        assert_eq!(clip(&mut app), "README.md");
        run(&mut app, "copy-path");
        assert_eq!(clip(&mut app), native(&file));
    }

    /// `dir/src/a.rs` open in the editor; the explorer root is `dir` but not focused.
    fn rename_app(dir: &Path, name: &str) -> (App, PathBuf) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let file = dir.join("src").join(name);
        std::fs::write(&file, "hi\n").unwrap();
        let mut app = App::new(Buffer::from_text("hi\n"), Some(file.clone()));
        app.explorer = Explorer::new(dir.to_path_buf());
        (app, file)
    }

    #[test]
    fn rename_from_the_editor_renames_the_current_file() {
        let (dir, _guard) = temp_dir();
        let (mut app, file) = rename_app(&dir, "a.rs");
        run(&mut app, "rename b.rs");
        finish_jobs(&mut app);
        assert!(!file.exists());
        assert!(dir.join("src").join("b.rs").is_file());
        assert_eq!(app.path(), Some(dir.join("src").join("b.rs").as_path()));
        assert_eq!(app.message.as_deref(), Some("Renamed a.rs → b.rs"));
        assert_eq!(app.recent_command, Some(CommandId::Rename));
        assert!(!app.is_dirty());
    }

    #[test]
    fn bare_rename_prefills_the_current_name() {
        let (dir, _guard) = temp_dir();
        let (mut app, _file) = rename_app(&dir, "a.rs");
        run(&mut app, "rename");
        let bar = app.command_bar.as_ref().expect("bar stays open");
        assert_eq!(bar.input, "rename a.rs");
        assert_eq!(bar.prompted, Some(CommandId::Rename));
        self::bar(&mut app, CommandBarAction::Submit);
        assert_eq!(app.message.as_deref(), Some("That is already the name"));

        app.command_bar = None;
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "rename");
        self::bar(&mut app, CommandBarAction::Submit);
        assert_eq!(app.command_bar.as_ref().unwrap().input, "rename a.rs");
        self::bar(&mut app, CommandBarAction::Insert("x".into()));
        self::bar(&mut app, CommandBarAction::Submit);
        finish_jobs(&mut app);
        assert!(
            dir.join("src").join("ax.rs").is_file(),
            "typing lands before the extension"
        );
        assert_eq!(app.message.as_deref(), Some("Renamed a.rs → ax.rs"));

        let mut untitled = App::new(Buffer::from_text(""), None);
        untitled.explorer = Explorer::new(dir.clone());
        run(&mut untitled, "rename");
        assert!(untitled.command_bar.is_none());
        assert_eq!(
            untitled.message.as_deref(),
            Some("This buffer has no file yet; save it first")
        );
    }

    #[test]
    fn rename_in_the_explorer_needs_no_file_mode_and_keeps_the_selection() {
        let (dir, _guard) = temp_dir();
        let hello = dir.join("hello.rs");
        std::fs::write(&hello, "hi\n").unwrap();
        let mut app = App::new(Buffer::from_text("hi\n"), Some(hello.clone()));
        focus_tree(&mut app, dir.clone(), vec![file_entry("hello.rs")]);
        assert!(!app.explorer.selecting);
        run(&mut app, "rename");
        assert_eq!(app.command_bar.as_ref().unwrap().input, "rename hello.rs");
        app.command_bar = None;
        run(&mut app, "rename notes.rs");
        finish_jobs(&mut app);
        assert!(dir.join("notes.rs").is_file());
        assert!(!hello.exists());
        assert_eq!(app.explorer.selected(), Some(Path::new("notes.rs")));
        assert_eq!(app.path(), Some(dir.join("notes.rs").as_path()));
        assert_eq!(app.message.as_deref(), Some("Renamed hello.rs → notes.rs"));
        assert_eq!(app.recent_explorer, Some(CommandId::Rename));
        assert!(app.explorer.focused, "focus stays in the explorer");
    }

    #[test]
    fn rename_with_a_path_moves_the_entry() {
        let (dir, _guard) = temp_dir();
        let (mut app, file) = rename_app(&dir, "a.md");
        run(&mut app, "rename docs/b.md");
        finish_jobs(&mut app);
        let moved = dir.join("src").join("docs").join("b.md");
        assert!(moved.is_file(), "missing folders are made");
        assert!(!file.exists());
        assert_eq!(app.path(), Some(moved.as_path()));
        assert_eq!(
            app.message.as_deref(),
            Some("Renamed src/a.md → src/docs/b.md")
        );

        run(&mut app, "rename /top.md");
        finish_jobs(&mut app);
        assert!(dir.join("top.md").is_file());
        assert_eq!(app.path(), Some(dir.join("top.md").as_path()));
        assert_eq!(
            app.message.as_deref(),
            Some("Renamed src/docs/b.md → top.md")
        );

        run(&mut app, "rename ../../out.md");
        assert_eq!(
            app.message.as_deref(),
            Some("That path is outside the workspace")
        );
        assert!(dir.join("top.md").is_file());
    }

    #[test]
    fn rename_refuses_clashes_empty_names_unsaved_and_no_folder() {
        let (dir, _guard) = temp_dir();
        let (mut app, file) = rename_app(&dir, "a.rs");
        std::fs::write(dir.join("src").join("b.rs"), "b\n").unwrap();
        assert_eq!(
            app.run_command(CommandId::Rename, Some("b.rs")),
            Err("src/b.rs already exists".to_string())
        );
        assert_eq!(
            app.run_command(CommandId::Rename, Some("  ")),
            Err("Enter a new name".to_string())
        );
        assert_eq!(
            app.run_command(CommandId::Rename, Some("..")),
            Err("Enter a file name with no folders".to_string())
        );
        app.handle(SemanticAction::InsertChar('!'));
        assert_eq!(
            app.run_command(CommandId::Rename, Some("c.rs")),
            Err("a.rs has unsaved changes; save it first".to_string())
        );
        assert!(
            app.take_jobs()
                .iter()
                .all(|job| !matches!(job, Job::Files { .. }))
        );
        assert!(file.is_file());

        let mut untitled = App::new(Buffer::from_text("x"), None);
        untitled.explorer = Explorer::new(dir.clone());
        assert_eq!(
            untitled.run_command(CommandId::Rename, Some("c.rs")),
            Err("This buffer has no file yet; save it first".to_string())
        );

        let (mut app, _file) = rename_app(&dir, "z.rs");
        app.explorer = Explorer::new(dir.join("missing"));
        assert_eq!(
            app.run_command(CommandId::Rename, Some("c.rs")),
            Err("No workspace folder is open".to_string())
        );

        let mut src = file_entry("src");
        src.is_dir = true;
        focus_tree(&mut app, dir.clone(), vec![src]);
        assert_eq!(
            app.run_command(CommandId::Rename, Some("src/inner")),
            Err("A folder cannot move into itself".to_string())
        );
    }

    #[test]
    fn renaming_a_folder_retargets_open_tabs_and_keeps_them_dirty() {
        let (dir, _guard) = temp_dir();
        let (mut app, _file) = rename_app(&dir, "lib.rs");
        app.handle(SemanticAction::InsertChar('!'));
        assert!(app.is_dirty());
        let mut src = file_entry("src");
        src.is_dir = true;
        focus_tree(&mut app, dir.clone(), vec![src]);
        run(&mut app, "rename core");
        finish_jobs(&mut app);
        assert!(dir.join("core").join("lib.rs").is_file());
        assert_eq!(app.path(), Some(dir.join("core").join("lib.rs").as_path()));
        assert!(app.is_dirty(), "unsaved edits survive the rename");
        assert_eq!(app.buffer().rope().to_string(), "!hi\n");
        assert_eq!(app.explorer.selected(), Some(Path::new("core")));
        assert_eq!(app.message.as_deref(), Some("Renamed src → core"));
    }

    #[test]
    fn rename_in_a_focused_preview_renames_its_source() {
        let (dir, _guard) = temp_dir();
        let file = dir.join("README.md");
        std::fs::write(&file, "# Readme\n").unwrap();
        let mut app = App::new(Buffer::from_text("# Readme\n"), Some(file.clone()));
        app.explorer = Explorer::new(dir.clone());
        run(&mut app, "preview split-right");
        app.handle(SemanticAction::FocusAdjacent(
            crate::action::PaneDirection::Right,
        ));
        assert!(app.preview_focused());
        run(&mut app, "rename");
        assert_eq!(app.command_bar.as_ref().unwrap().input, "rename README.md");
        app.command_bar = None;
        run(&mut app, "rename GUIDE.md");
        finish_jobs(&mut app);
        assert!(dir.join("GUIDE.md").is_file());
        assert!(!file.exists());
        assert_eq!(app.previews().len(), 1, "the preview stays open");
        let source = app.previews()[0].source;
        let tab = app.find_tab(source).expect("preview still has its source");
        assert_eq!(tab.path.as_deref(), Some(dir.join("GUIDE.md").as_path()));
        assert_eq!(app.message.as_deref(), Some("Renamed README.md → GUIDE.md"));
    }

    #[test]
    fn case_only_renames_are_not_clashes() {
        assert!(case_only_rename(Path::new("/w/a.md"), Path::new("/w/A.md")));
        assert!(!case_only_rename(
            Path::new("/w/a.md"),
            Path::new("/w/a.md")
        ));
        assert!(!case_only_rename(
            Path::new("/w/a.md"),
            Path::new("/x/A.md")
        ));
        assert!(!case_only_rename(
            Path::new("/w/a.md"),
            Path::new("/w/b.md")
        ));

        let (dir, _guard) = temp_dir();
        let (mut app, _file) = rename_app(&dir, "a.md");
        run(&mut app, "rename A.md");
        finish_jobs(&mut app);
        assert!(dir.join("src").join("A.md").is_file());
        assert_eq!(app.path(), Some(dir.join("src").join("A.md").as_path()));
        assert_eq!(app.message.as_deref(), Some("Renamed a.md → A.md"));
    }

    fn bar_input(app: &App) -> (String, usize) {
        let bar = app.command_bar.as_ref().expect("bar open");
        (bar.input.clone(), bar.cursor())
    }

    #[test]
    fn command_bar_edits_at_the_cursor() {
        use crate::command::LineMove;
        let mut app = App::new(numbered_lines(400), None);
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "goto 12");
        bar(&mut app, CommandBarAction::Cursor(LineMove::Left));
        bar(&mut app, CommandBarAction::Cursor(LineMove::Left));
        type_in_bar(&mut app, "3");
        assert_eq!(bar_input(&app), ("goto 312".into(), 6));
        bar(&mut app, CommandBarAction::Backspace);
        assert_eq!(bar_input(&app), ("goto 12".into(), 5));
        bar(&mut app, CommandBarAction::DeleteForward);
        assert_eq!(bar_input(&app), ("goto 2".into(), 5));
        bar(&mut app, CommandBarAction::AcceptHint);
        assert_eq!(
            bar_input(&app),
            ("goto 2".into(), 6),
            "Right moves when not at the end"
        );
        bar(&mut app, CommandBarAction::Cursor(LineMove::Home));
        assert_eq!(bar_input(&app).1, 0);
        bar(&mut app, CommandBarAction::Cursor(LineMove::WordRight));
        assert_eq!(bar_input(&app).1, 4);
        bar(&mut app, CommandBarAction::Cursor(LineMove::End));
        type_in_bar(&mut app, "5");
        bar(&mut app, CommandBarAction::Cursor(LineMove::WordLeft));
        assert_eq!(bar_input(&app), ("goto 25".into(), 5));
        bar(&mut app, CommandBarAction::Cursor(LineMove::End));
        bar(&mut app, CommandBarAction::DeleteWordBack);
        assert_eq!(bar_input(&app), ("goto ".into(), 5));
        type_in_bar(&mut app, "30");
        bar(&mut app, CommandBarAction::Submit);
        assert_eq!(app.buffer().cursor_line_col().0, 29);
    }

    #[test]
    fn command_bar_cursor_steps_over_thai_marks_whole() {
        use crate::command::LineMove;
        let mut app = App::new(Buffer::from_text(""), None);
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "new-file ไฟล์");
        let end = bar_input(&app).1;
        bar(&mut app, CommandBarAction::Cursor(LineMove::Left));
        assert_eq!(
            bar_input(&app).1,
            end - "ล์".len(),
            "ล and its mark move as one"
        );
        bar(&mut app, CommandBarAction::Backspace);
        assert_eq!(bar_input(&app).0, "new-file ไล์");
        bar(&mut app, CommandBarAction::DeleteForward);
        assert_eq!(bar_input(&app).0, "new-file ไ");
    }

    #[test]
    fn right_accepts_the_hint_only_at_the_end_and_the_ghost_hides_mid_text() {
        use crate::command::LineMove;
        let mut app = App::new(Buffer::from_text(""), None);
        let mut src = file_entry("src");
        src.is_dir = true;
        focus_tree(&mut app, PathBuf::from("/work"), vec![src]);
        app.explorer.enter_select();
        app.handle(SemanticAction::OpenCommandBar);
        type_in_bar(&mut app, "move s");
        assert_eq!(app.argument_ghost().as_deref(), Some("rc"));
        bar(&mut app, CommandBarAction::Cursor(LineMove::Left));
        assert_eq!(
            app.argument_ghost(),
            None,
            "no ghost while editing mid-text"
        );
        bar(&mut app, CommandBarAction::AcceptHint);
        assert_eq!(bar_input(&app), ("move s".into(), 6), "Right only moved");
        bar(&mut app, CommandBarAction::AcceptHint);
        assert_eq!(
            bar_input(&app),
            ("move src".into(), 8),
            "at the end Right accepts"
        );
    }

    #[test]
    fn rename_prefill_puts_the_cursor_before_the_extension() {
        let (dir, _guard) = temp_dir();
        let (mut app, _file) = rename_app(&dir, "index.html");
        run(&mut app, "rename");
        assert_eq!(
            bar_input(&app),
            ("rename index.html".into(), "rename index".len())
        );

        let (mut app, _file) = rename_app(&dir, "Makefile");
        run(&mut app, "rename");
        assert_eq!(
            bar_input(&app),
            ("rename Makefile".into(), "rename Makefile".len())
        );

        let (mut app, _file) = rename_app(&dir, ".gitignore");
        run(&mut app, "rename");
        assert_eq!(bar_input(&app).1, "rename .gitignore".len());

        std::fs::create_dir(dir.join("v1.2")).unwrap();
        let mut folder = file_entry("v1.2");
        folder.is_dir = true;
        focus_tree(&mut app, dir.clone(), vec![folder]);
        app.command_bar = None;
        run(&mut app, "rename");
        assert_eq!(
            bar_input(&app),
            ("rename v1.2".into(), "rename v1.2".len()),
            "folders keep the cursor at the end"
        );
    }

    #[test]
    fn long_copied_paths_keep_their_end_in_the_message() {
        let long = format!("{}/ARCHITECTURE.md", "very-long-folder/".repeat(8));
        let shown = truncate_start(&long, COPY_SHOWN);
        assert!(shown.starts_with('…'));
        assert!(shown.ends_with("/ARCHITECTURE.md"));
        assert_eq!(shown.width(), COPY_SHOWN);
        assert_eq!(truncate_start("short.md", COPY_SHOWN), "short.md");
    }

    fn select_hello(app: &mut App) {
        for _ in 0..5 {
            app.handle(SemanticAction::Move {
                movement: Movement::Right,
                extend: true,
            });
        }
    }

    fn arrow(app: &mut App, movement: Movement) {
        app.handle(SemanticAction::Move {
            movement,
            extend: false,
        });
    }

    #[test]
    fn selection_stays_while_the_cursor_moves_and_deselect_clears_it() {
        let mut app = App::new(numbered_lines(60), None);
        app.view_mut().resize(80, 10);
        app.buffer_mut().select_span(0, 4);
        app.handle(SemanticAction::PageDown { extend: false });
        arrow(&mut app, Movement::Down);
        run(&mut app, "goto 40");
        assert_eq!(app.buffer().cursor_line_col().0, 39);
        assert_eq!(app.buffer().highlighted_text(), "0\n1\n");

        app.handle(SemanticAction::Copy);
        assert_eq!(clip(&mut app), "0\n1\n");

        app.handle(SemanticAction::Deselect);
        assert!(app.buffer().highlight().is_empty());
        assert_eq!(app.buffer().cursor_line_col().0, 39);
        app.handle(SemanticAction::Deselect);
        assert_eq!(app.message.as_deref(), Some("Nothing selected"));

        app.buffer_mut().select_span(0, 1);
        arrow(&mut app, Movement::DocumentEnd);
        run(&mut app, "deselect");
        assert!(app.buffer().highlight().is_empty());
        assert_eq!(app.recent_command, Some(CommandId::Deselect));
    }

    #[test]
    fn ctrl_d_deselects_in_the_editor() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(Buffer::from_text("hello world"), None);
        select_hello(&mut app);
        arrow(&mut app, Movement::LineEnd);
        let ctrl_d = Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        let action = crate::input::route(&ctrl_d, app.focus(), false).unwrap();
        assert_eq!(action, SemanticAction::Deselect);
        app.handle(action);
        assert!(app.buffer().highlight().is_empty());
        assert_eq!(app.buffer().rope().to_string(), "hello world");
    }

    #[test]
    fn typing_away_from_a_sticky_selection_edits_at_the_cursor() {
        let mut app = App::new(Buffer::from_text("hello world"), None);
        select_hello(&mut app);
        arrow(&mut app, Movement::LineEnd);
        app.handle(SemanticAction::InsertChar('!'));
        app.handle(SemanticAction::DeleteBackward);
        app.handle(SemanticAction::InsertText("?".to_string()));
        assert_eq!(app.buffer().rope().to_string(), "hello world?");
        assert!(app.buffer().highlight().is_empty());

        select_hello_at_start(&mut app);
        arrow(&mut app, Movement::Left);
        app.handle(SemanticAction::InsertChar('X'));
        assert_eq!(app.buffer().rope().to_string(), "X world?");

        select_hello_at_start(&mut app);
        arrow(&mut app, Movement::LineEnd);
        app.clipboard.set_text("pasted".to_string()).unwrap();
        app.handle(SemanticAction::Paste);
        assert_eq!(app.buffer().rope().to_string(), "X world?pasted");
    }

    fn select_hello_at_start(app: &mut App) {
        app.buffer_mut().move_to(0, false);
        app.buffer_mut().deselect();
        app.handle(SemanticAction::Move {
            movement: Movement::WordRight,
            extend: true,
        });
    }

    #[test]
    fn cut_and_undo_with_a_sticky_selection() {
        let mut app = App::new(Buffer::from_text("hello world"), None);
        select_hello(&mut app);
        arrow(&mut app, Movement::LineEnd);
        app.handle(SemanticAction::Cut);
        assert_eq!(clip(&mut app), "hello");
        assert_eq!(app.buffer().rope().to_string(), " world");

        app.handle(SemanticAction::Undo);
        assert_eq!(app.buffer().rope().to_string(), "hello world");
        arrow(&mut app, Movement::LineEnd);
        app.handle(SemanticAction::Undo);
        app.handle(SemanticAction::Redo);
        app.handle(SemanticAction::Redo);
        arrow(&mut app, Movement::Left);
        app.handle(SemanticAction::InsertChar('x'));
        let len = app.buffer().rope().len_chars();
        assert!(app.buffer().highlight().to() <= len);
    }

    fn pane(app: &mut App, action: PaneSelectAction) {
        app.handle(SemanticAction::PaneSelect(action));
    }

    /// Explorer on the left, a top pane, and two side-by-side panes below it.
    fn four_surfaces() -> (App, EditorId, EditorId, EditorId) {
        let mut app = App::new(Buffer::from_text("top"), None);
        app.set_screen_size(100, 30);
        let top = app.active_id();
        run(&mut app, "split-down");
        app.handle(SemanticAction::InsertChar('L'));
        let left = app.active_id();
        run(&mut app, "split-right");
        app.handle(SemanticAction::InsertChar('R'));
        let right = app.active_id();
        run(&mut app, "explorer");
        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        assert_eq!(app.active_id(), left);
        (app, top, left, right)
    }

    #[test]
    fn pane_mode_moves_a_candidate_across_many_windows_and_enter_focuses_it() {
        let (mut app, top, left, right) = four_surfaces();
        app.handle(SemanticAction::FocusPrefix);
        assert_eq!(app.pane_candidate(), Some(Surface::Editor(left)));

        pane(&mut app, PaneSelectAction::Move(PaneDirection::Right));
        assert_eq!(app.pane_candidate(), Some(Surface::Editor(right)));
        assert_eq!(app.active_id(), left, "focus waits for Enter");
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Up));
        assert_eq!(app.pane_candidate(), Some(Surface::Editor(top)));
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Left));
        assert_eq!(app.pane_candidate(), Some(Surface::Sidebar));
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Left));
        assert_eq!(app.pane_candidate(), Some(Surface::Sidebar));
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Right));
        assert!(matches!(app.pane_candidate(), Some(Surface::Editor(_))));
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Down));
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Right));
        assert_eq!(app.pane_candidate(), Some(Surface::Editor(right)));

        pane(&mut app, PaneSelectAction::Confirm);
        assert!(app.pane_select.is_none());
        assert_eq!(app.focus(), Focus::Editor);
        assert_eq!(app.active_id(), right);
        assert_eq!(app.buffer().rope().to_string(), "R");
    }

    #[test]
    fn pane_mode_esc_keeps_focus_and_ctrl_w_again_confirms() {
        let (mut app, top, left, _) = four_surfaces();
        app.handle(SemanticAction::FocusPrefix);
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Up));
        assert_eq!(app.pane_candidate(), Some(Surface::Editor(top)));
        pane(&mut app, PaneSelectAction::Cancel);
        assert!(app.pane_select.is_none());
        assert_eq!(app.active_id(), left);
        assert_eq!(app.buffer().rope().to_string(), "L");

        app.handle(SemanticAction::FocusPrefix);
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Left));
        app.handle(SemanticAction::FocusPrefix);
        assert!(app.pane_select.is_none());
        assert_eq!(app.focus(), Focus::Sidebar);

        app.handle(SemanticAction::FocusPrefix);
        assert_eq!(app.pane_candidate(), Some(Surface::Sidebar));
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Right));
        pane(&mut app, PaneSelectAction::Confirm);
        assert_eq!(app.focus(), Focus::Editor);
    }

    #[test]
    fn pane_mode_falls_back_when_the_candidate_window_closes() {
        let (mut app, _, left, right) = four_surfaces();
        app.handle(SemanticAction::FocusPrefix);
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Left));
        assert_eq!(app.pane_candidate(), Some(Surface::Sidebar));
        app.explorer.open = false;
        assert_eq!(app.pane_candidate(), Some(Surface::Editor(left)));
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Right));
        assert_eq!(app.pane_candidate(), Some(Surface::Editor(right)));
        app.explorer.open = true;
        pane(&mut app, PaneSelectAction::Cancel);
        pane(&mut app, PaneSelectAction::Confirm);
        assert_eq!(app.active_id(), left);
    }

    #[test]
    fn pane_mode_starts_from_a_focused_preview() {
        let mut app = markdown_app("# Title\n");
        run(&mut app, "preview split-right");
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Right));
        assert!(app.preview_focused());
        app.handle(SemanticAction::FocusPrefix);
        assert!(app.pane_select.is_some());
        assert_ne!(app.message.as_deref(), Some("The preview is read-only"));
        pane(&mut app, PaneSelectAction::Move(PaneDirection::Left));
        pane(&mut app, PaneSelectAction::Confirm);
        assert!(!app.preview_focused());
        assert_eq!(app.buffer().rope().to_string(), "# Title\n");
    }

    #[test]
    fn ctrl_up_down_jump_between_blank_lines_and_shift_extends() {
        let text = "a\nb\n\n\nc\n  \nd";
        let mut app = App::new(Buffer::from_text(text), None);
        let line = |app: &App| app.buffer().cursor_line_col().0;
        let down = |app: &mut App, extend| {
            app.handle(SemanticAction::Move {
                movement: Movement::ParagraphDown,
                extend,
            })
        };
        down(&mut app, false);
        assert_eq!(line(&app), 2);
        down(&mut app, false);
        assert_eq!(line(&app), 5);
        down(&mut app, false);
        assert_eq!(app.buffer().selection().head, text.chars().count());
        app.handle(SemanticAction::Move {
            movement: Movement::ParagraphUp,
            extend: true,
        });
        assert_eq!(line(&app), 5);
        assert_eq!(app.buffer().selected_text(), "  \nd");
        app.handle(SemanticAction::Move {
            movement: Movement::ParagraphUp,
            extend: false,
        });
        assert_eq!(line(&app), 3);
        assert_eq!(
            app.buffer().highlighted_text(),
            "  \nd",
            "sticky selection stays"
        );
    }

    #[test]
    fn ctrl_up_down_still_scroll_a_focused_preview() {
        let text: String = (0..60).map(|i| format!("line {i}\n\n")).collect();
        let mut app = markdown_app(&text);
        run(&mut app, "preview split-right");
        let preview = app.previews()[0].pane;
        app.resize_panes(&[(preview, 30, 12)]);
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Right));
        assert!(app.preview_focused());
        app.handle(SemanticAction::Move {
            movement: Movement::ParagraphDown,
            extend: false,
        });
        assert_eq!(app.previews()[0].scroll, 1);
        assert_ne!(app.message.as_deref(), Some("The preview is read-only"));
        app.handle(SemanticAction::Move {
            movement: Movement::ParagraphUp,
            extend: false,
        });
        assert_eq!(app.previews()[0].scroll, 0);
    }

    #[test]
    fn agent_prompt_moves_by_word_like_the_editor() {
        let mut app = App::new(Buffer::from_text(""), None);
        app.handle(SemanticAction::ToggleAgent);
        assert_eq!(app.focus(), Focus::Agent);
        app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
            "fix  foo.bar(x)".into(),
        )));
        let word = |app: &mut App, right, extend| {
            app.handle(SemanticAction::Agent(crate::action::AgentAction::Word {
                right,
                extend,
            }));
            app.agent.cursor
        };
        let lefts: Vec<_> = (0..6).map(|_| word(&mut app, false, false)).collect();
        assert_eq!(lefts, [14, 13, 12, 9, 8, 5]);
        assert_eq!(word(&mut app, false, false), 0);
        let rights: Vec<_> = (0..4).map(|_| word(&mut app, true, false)).collect();
        assert_eq!(rights, [3, 8, 9, 12]);
        assert_eq!(word(&mut app, true, true), 13);
        assert_eq!(app.agent.anchor, 12);
    }

    /// Settings → AI, inside the section, on the row for `id`.
    fn ai_row(app: &mut App, id: crate::settings::SettingId) {
        use crate::settings::sections;
        run(app, "setting");
        let section = sections().iter().position(|s| s.name == "AI").unwrap();
        let row = sections()[section]
            .items
            .iter()
            .position(|item| item.id == id)
            .unwrap();
        let page = app.settings.as_mut().unwrap();
        page.section = section;
        page.inside = true;
        page.row = row;
    }

    fn settings(app: &mut App, action: SettingsAction) {
        app.handle(SemanticAction::Settings(action));
    }

    #[test]
    fn the_ai_section_lists_every_provider_knob_in_order() {
        use crate::settings::sections;
        let ai = sections().iter().find(|s| s.name == "AI").unwrap();
        let labels: Vec<&str> = ai.items.iter().map(|item| item.label).collect();
        assert_eq!(
            labels,
            [
                "Assistant",
                "Provider",
                "Server",
                "Model",
                "API key",
                "Model context",
                "Model max output",
                "Model tools",
                "Detected limits",
                "Max tokens",
                "Request timeout",
                "Retries",
                "Streaming",
                "Auto-approve tools",
                "Thinking",
                "Context size",
                "Auto compact",
                "Keep tokens",
                "Compact buffer",
                "OpenRouter app name",
                "OpenRouter referer",
                "Add provider",
                "Provider name",
                "Provider kind",
                "API key variable",
                "Saved models",
                "Delete provider",
                "Clear recent history",
            ]
        );
        for item in ai.items.iter().filter(|item| {
            !matches!(
                item.id,
                crate::settings::SettingId::AiClearRecent
                    | crate::settings::SettingId::AiDetected
                    | crate::settings::SettingId::AiProviderDelete
            )
        }) {
            let text = crate::settings::AiPrefs::is_text(item.id);
            let choices = !crate::settings::AiPrefs::choice_names(item.id).is_empty();
            assert!(text != choices, "{} is either typed or picked", item.label);
        }
    }

    #[test]
    fn named_providers_are_added_edited_and_deleted_from_settings() {
        use crate::settings::{AiProvider, SettingId};
        let mut app = App::new(Buffer::new(), None);
        let type_row = |app: &mut App, id: SettingId, text: &str| {
            ai_row(app, id);
            settings(app, SettingsAction::Enter);
            for _ in 0..40 {
                settings(app, SettingsAction::DeleteChar);
            }
            settings(app, SettingsAction::Insert(text.into()));
            settings(app, SettingsAction::Enter);
        };
        ai_row(&mut app, SettingId::AiProviderName);
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(
            app.message.as_deref(),
            Some("Only for a named provider. Add one first")
        );
        type_row(&mut app, SettingId::AiProviderAdd, "Lab GPU");
        assert_eq!(app.ai.active, "Lab GPU");
        assert_eq!(
            app.message.as_deref(),
            Some("Added Lab GPU; set its Server, Model, and API key below")
        );
        type_row(&mut app, SettingId::AiServer, "http://10.1.1.5:11434/v1");
        type_row(&mut app, SettingId::AiModel, "qwen3:32b");
        type_row(&mut app, SettingId::AiProviderKeyEnv, "LAB-KEY");
        assert_eq!(
            app.message.as_deref(),
            Some("API key variable is letters, digits, and _")
        );
        settings(&mut app, SettingsAction::Back);
        type_row(&mut app, SettingId::AiProviderKeyEnv, "LAB_KEY");
        type_row(
            &mut app,
            SettingId::AiProviderModels,
            "qwen3:32b, gemma3 ,, qwen3:32b",
        );
        type_row(&mut app, SettingId::AiProviderName, "Lab");
        let entry = &app.ai.named[0];
        assert_eq!(entry.name, "Lab");
        assert_eq!(entry.api_key_env, "LAB_KEY");
        assert_eq!(entry.models, ["qwen3:32b", "gemma3"]);
        assert_eq!(app.ai.endpoint(), "http://10.1.1.5:11434/v1");

        // The built-in Ollama kept its default server.
        app.ai.switch_provider(AiProvider::Ollama);
        assert_eq!(app.ai.endpoint(), "http://127.0.0.1:11434/v1");
        app.ai.switch_named("Lab");

        ai_row(&mut app, SettingId::AiProviderDelete);
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(
            app.message.as_deref(),
            Some("Press Enter again to delete Lab")
        );
        assert_eq!(app.ai.named.len(), 1);
        settings(&mut app, SettingsAction::Enter);
        assert!(app.ai.named.is_empty());
        assert_eq!(
            app.message.as_deref(),
            Some("Deleted Lab; now using Ollama")
        );
    }

    #[test]
    fn a_turn_goes_to_the_named_providers_server_and_key() {
        let mut app = App::new(Buffer::new(), None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.agent_tx = Some(tx);
        app.ai
            .switch_provider(crate::settings::AiProvider::OpenaiCompatible);
        app.ai.add_named("Groq").unwrap();
        app.ai.server = "https://api.groq.com/openai/v1".into();
        app.ai.model = "llama-3.3-70b".into();
        app.ai.api_key = "gsk".into();
        app.agent.open = true;
        app.agent.focused = true;
        app.agent.prompt = "/provider ollama".into();
        app.submit_agent();
        assert!(app.ai.active.is_empty());
        app.agent.prompt = "/provider groq".into();
        app.submit_agent();
        assert_eq!(app.ai.active, "Groq");
        let line = &app.agent.transcript.last().unwrap().text;
        assert!(line.contains("provider Groq · openai-compatible"), "{line}");
        app.agent.prompt = "hi".into();
        app.submit_agent();
        let Ok(crate::agent::AgentCommand::Turn {
            server,
            model,
            api_key,
            ollama_native,
            ..
        }) = rx.try_recv()
        else {
            panic!("no turn");
        };
        assert_eq!(server, "https://api.groq.com/openai/v1");
        assert_eq!(model, "llama-3.3-70b");
        assert_eq!(api_key, "gsk");
        assert!(!ollama_native);
    }

    #[test]
    fn model_tools_is_per_model_and_reaches_the_request() {
        use crate::agent::ToolsMode;
        use crate::settings::{AiProvider, SettingId};
        let mut app = App::new(Buffer::new(), None);
        ai_row(&mut app, SettingId::AiModelTools);
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.message.as_deref(), Some("Set a model first"));
        app.ai.model = "gemma3".into();
        app.ai.set_choice(SettingId::AiModelTools, 2);
        assert_eq!(app.ai.model_tools_mode(), ToolsMode::Off);
        assert_eq!(crate::app::agent::ai_tuning(&app.ai).tools, ToolsMode::Off);
        app.ai.model = "qwen3".into();
        assert_eq!(app.ai.model_tools_mode(), ToolsMode::Auto);
        assert_eq!(crate::app::agent::ai_tuning(&app.ai).tools, ToolsMode::Auto);
        app.ai.switch_provider(AiProvider::LmStudio);
        app.ai.model = "gemma3".into();
        assert_eq!(app.ai.model_tools_mode(), ToolsMode::Auto, "other provider");
        app.ai.switch_provider(AiProvider::Ollama);
        app.ai.model = "gemma3".into();
        assert_eq!(app.ai.choice_token(SettingId::AiModelTools), "off");
        app.ai.reset(SettingId::AiModelTools);
        assert!(app.ai.model_tools.is_empty());
    }

    #[test]
    fn a_detection_is_saved_and_enter_forgets_it() {
        use crate::agent::AgentEvent;
        use crate::settings::SettingId;
        let mut app = App::new(Buffer::new(), None);
        app.ai.model = "detect-model".into();
        let key = crate::agent::capability_key_for(&app.ai.endpoint(), "detect-model", true);
        app.handle_agent(AgentEvent::Detected {
            key: key.clone(),
            no_tools: true,
            no_think: false,
        });
        assert!(app.ai.detected.no_tools.contains(&key));
        assert_eq!(app.ai.detected_now(), (true, false));
        ai_row(&mut app, SettingId::AiDetected);
        settings(&mut app, SettingsAction::Enter);
        assert!(app.ai.detected.is_empty());
        assert_eq!(
            app.message.as_deref(),
            Some("Forgot what detect-model could not do; it is asked again next turn")
        );
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(
            app.message.as_deref(),
            Some("Nothing detected for this model")
        );
    }

    #[test]
    fn model_limit_rows_belong_to_the_current_model_only() {
        use crate::settings::{AiProvider, SettingId};
        let mut app = App::new(Buffer::new(), None);
        ai_row(&mut app, SettingId::AiModelContext);
        settings(&mut app, SettingsAction::Enter);
        assert!(app.settings.as_ref().unwrap().text.is_none());
        assert_eq!(app.message.as_deref(), Some("Set a model first"));

        app.ai.model = "qwen3:8b".into();
        let type_row = |app: &mut App, id: SettingId, text: &str| {
            ai_row(app, id);
            settings(app, SettingsAction::Enter);
            for _ in 0..12 {
                settings(app, SettingsAction::DeleteChar);
            }
            settings(app, SettingsAction::Insert(text.into()));
            settings(app, SettingsAction::Enter);
        };
        type_row(&mut app, SettingId::AiModelContext, "40_960");
        type_row(&mut app, SettingId::AiModelMaxOutput, "2048");
        assert_eq!(app.ai.resolved_context_size(), 40_960);
        assert_eq!(app.ai.resolved_max_tokens(), Some(2048));
        assert_eq!(app.ai.context_size, "16384", "Context size is untouched");
        let tuning = crate::app::agent::ai_tuning(&app.ai);
        assert_eq!(tuning.max_tokens, Some(2048));

        type_row(&mut app, SettingId::AiModelContext, "12");
        assert_eq!(
            app.message.as_deref(),
            Some("Model context is blank or 1024 to 2000000")
        );
        settings(&mut app, SettingsAction::Back);

        // Another model, or the same name on another provider, has none.
        app.ai.model = "llama3.2".into();
        assert_eq!(app.ai.resolved_context_size(), 16384);
        app.ai.model = "qwen3:8b".into();
        app.ai.switch_provider(AiProvider::LmStudio);
        app.ai.model = "qwen3:8b".into();
        assert_eq!(app.ai.resolved_context_size(), 16384);
        app.ai.switch_provider(AiProvider::Ollama);
        assert_eq!(app.ai.resolved_context_size(), 40_960);

        // Blank goes back to the global rows and drops the entry.
        type_row(&mut app, SettingId::AiModelContext, "");
        type_row(&mut app, SettingId::AiModelMaxOutput, "");
        assert!(app.ai.model_limits.is_empty());
        assert_eq!(app.ai.resolved_max_tokens(), Some(16384));
    }

    #[test]
    fn a_turn_sends_the_models_own_context_and_max_output() {
        let mut app = App::new(Buffer::new(), None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.agent_tx = Some(tx);
        app.ai.model = "qwen3:8b".into();
        app.ai.set_model_limits(crate::settings::ModelLimits {
            context: Some(65_536),
            max_output: Some(4096),
        });
        app.agent.open = true;
        app.agent.focused = true;
        app.agent.prompt = "hi".into();
        app.submit_agent();
        let Ok(crate::agent::AgentCommand::Turn {
            num_ctx, tuning, ..
        }) = rx.try_recv()
        else {
            panic!("no turn");
        };
        assert_eq!(num_ctx, Some(65_536));
        assert_eq!(tuning.max_tokens, Some(4096));
    }

    #[test]
    fn keep_tokens_and_compact_buffer_are_typed_and_checked() {
        use crate::settings::SettingId;
        let mut app = App::new(Buffer::new(), None);
        let retype = |app: &mut App, text: &str| {
            for _ in 0..12 {
                settings(app, SettingsAction::DeleteChar);
            }
            settings(app, SettingsAction::Insert(text.into()));
            settings(app, SettingsAction::Enter);
        };
        ai_row(&mut app, SettingId::AiCompactKeep);
        settings(&mut app, SettingsAction::Enter);
        retype(&mut app, "8_000");
        assert_eq!(app.ai.compact_keep, 8_000);
        settings(&mut app, SettingsAction::Enter);
        retype(&mut app, "12");
        assert_eq!(app.ai.compact_keep, 8_000);
        assert_eq!(
            app.message.as_deref(),
            Some("Keep tokens is 1000 to 200000")
        );
        settings(&mut app, SettingsAction::Back);
        ai_row(&mut app, SettingId::AiCompactBuffer);
        settings(&mut app, SettingsAction::Enter);
        retype(&mut app, "20%");
        assert_eq!(app.ai.compact_buffer, 20);
        settings(&mut app, SettingsAction::Enter);
        retype(&mut app, "80");
        assert_eq!(app.ai.compact_buffer, 20);
        assert_eq!(
            app.message.as_deref(),
            Some("Compact buffer is 5 to 50 percent")
        );
    }

    #[test]
    fn a_settings_text_row_edits_at_the_cursor_like_the_command_bar() {
        use crate::command::LineMove;
        use crate::settings::SettingId;
        let mut app = App::new(Buffer::new(), None);
        ai_row(&mut app, SettingId::AiServer);
        settings(&mut app, SettingsAction::Enter);
        let value = |app: &App| {
            app.settings
                .as_ref()
                .unwrap()
                .text
                .as_ref()
                .unwrap()
                .value()
                .to_string()
        };
        assert_eq!(value(&app), "http://127.0.0.1:11434/v1");
        settings(&mut app, SettingsAction::Cursor(LineMove::WordLeft));
        settings(&mut app, SettingsAction::Cursor(LineMove::WordLeft));
        settings(&mut app, SettingsAction::DeleteWordBack);
        settings(&mut app, SettingsAction::Insert("11435".into()));
        assert_eq!(value(&app), "http://127.0.0.1:11435/v1");
        settings(&mut app, SettingsAction::Cursor(LineMove::Home));
        settings(&mut app, SettingsAction::DeleteForward);
        settings(&mut app, SettingsAction::Insert("H".into()));
        settings(&mut app, SettingsAction::Cursor(LineMove::End));
        settings(&mut app, SettingsAction::DeleteChar);
        settings(&mut app, SettingsAction::Insert("2".into()));
        assert_eq!(value(&app), "Http://127.0.0.1:11435/v2");
        settings(&mut app, SettingsAction::Enter);
        assert!(app.settings.as_ref().unwrap().text.is_none());
        assert_eq!(app.ai.server, "Http://127.0.0.1:11435/v2");
        // Typing the default back stores an empty server.
        settings(&mut app, SettingsAction::Enter);
        app.settings.as_mut().unwrap().text = Some(crate::settings::TextDraft::new(
            "http://127.0.0.1:11434/v1".into(),
        ));
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.ai.server, "");
    }

    #[test]
    fn a_bad_number_keeps_the_draft_open_and_says_why() {
        use crate::settings::SettingId;
        let mut app = App::new(Buffer::new(), None);
        ai_row(&mut app, SettingId::AiRetries);
        settings(&mut app, SettingsAction::Enter);
        settings(&mut app, SettingsAction::DeleteChar);
        settings(&mut app, SettingsAction::Insert("42".into()));
        settings(&mut app, SettingsAction::Enter);
        assert!(app.settings.as_ref().unwrap().text.is_some());
        assert_eq!(app.message.as_deref(), Some("Retries is 0 to 10"));
        assert_eq!(app.ai.retries, crate::settings::DEFAULT_RETRIES);
        settings(&mut app, SettingsAction::DeleteChar);
        settings(&mut app, SettingsAction::DeleteChar);
        settings(&mut app, SettingsAction::Insert("0".into()));
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.ai.retries, 0);

        let mut app = App::new(Buffer::new(), None);
        ai_row(&mut app, SettingId::AiMaxTokens);
        settings(&mut app, SettingsAction::Enter);
        settings(&mut app, SettingsAction::Insert("lots".into()));
        settings(&mut app, SettingsAction::Enter);
        assert!(app.settings.as_ref().unwrap().text.is_some());
        settings(&mut app, SettingsAction::Back);
        settings(&mut app, SettingsAction::Enter);
        settings(&mut app, SettingsAction::Insert("4096".into()));
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.ai.max_tokens, "4096");
        settings(&mut app, SettingsAction::Reset);
        assert_eq!(app.ai.max_tokens, "");

        let mut app = App::new(Buffer::new(), None);
        ai_row(&mut app, SettingId::AiTimeout);
        settings(&mut app, SettingsAction::Enter);
        app.settings.as_mut().unwrap().text = Some(crate::settings::TextDraft::new("120".into()));
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.ai.request_timeout, 120);
    }

    #[test]
    fn the_provider_picker_has_four_choices_and_swaps_each_ones_values() {
        use crate::settings::{AiProvider, SettingId};
        let mut app = App::new(Buffer::new(), None);
        app.ai.model = "qwen3:8b".into();
        ai_row(&mut app, SettingId::AiProvider);
        settings(&mut app, SettingsAction::Enter);
        assert!(app.settings.as_ref().unwrap().menu.is_some());
        for _ in 0..3 {
            settings(&mut app, SettingsAction::Down);
        }
        assert_eq!(app.ai.provider, AiProvider::OpenRouter);
        assert_eq!(app.ai.model, "");
        assert_eq!(app.ai.endpoint(), "https://openrouter.ai/api/v1");
        settings(&mut app, SettingsAction::Back);
        assert_eq!(app.ai.provider, AiProvider::Ollama, "Esc restores");
        assert_eq!(app.ai.model, "qwen3:8b");
        settings(&mut app, SettingsAction::Enter);
        settings(&mut app, SettingsAction::Last);
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.ai.provider, AiProvider::OpenRouter);
        app.ai.model = "openai/gpt-4o-mini".into();
        settings(&mut app, SettingsAction::Enter);
        settings(&mut app, SettingsAction::First);
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.ai.model, "qwen3:8b");
        assert_eq!(
            app.ai
                .profiles
                .get(&AiProvider::OpenRouter)
                .map(|p| p.model.as_str()),
            Some("openai/gpt-4o-mini")
        );
    }

    #[test]
    fn ollama_only_and_openrouter_only_rows_refuse_to_edit_elsewhere() {
        use crate::settings::{AiProvider, SettingId};
        let mut app = App::new(Buffer::new(), None);
        ai_row(&mut app, SettingId::AiAppName);
        settings(&mut app, SettingsAction::Enter);
        assert!(app.settings.as_ref().unwrap().text.is_none());
        assert_eq!(
            app.message.as_deref(),
            Some("Only used when the provider is OpenRouter")
        );
        app.ai.switch_provider(AiProvider::OpenRouter);
        settings(&mut app, SettingsAction::Enter);
        assert!(app.settings.as_ref().unwrap().text.is_some());
        settings(&mut app, SettingsAction::Back);
        // Context size is the auto compact budget for every provider.
        ai_row(&mut app, SettingId::AiContextSize);
        settings(&mut app, SettingsAction::Enter);
        assert!(app.settings.as_ref().unwrap().text.is_some());
    }

    #[test]
    fn model_with_no_name_lists_models_off_the_ui_thread() {
        let mut app = App::new(Buffer::new(), None);
        app.ai
            .switch_provider(crate::settings::AiProvider::OpenRouter);
        app.ai.api_key = "sk-saved".into();
        app.slash_model("");
        let job = app
            .take_jobs()
            .into_iter()
            .find(|job| matches!(job, Job::ListModels { .. }))
            .expect("a ListModels job");
        let Job::ListModels { url, headers, .. } = job else {
            unreachable!()
        };
        assert_eq!(url, "https://openrouter.ai/api/v1/models");
        assert!(headers.iter().any(|(name, _)| name == "X-Title"));
        let before = app.agent.transcript.len();
        app.handle_event(AppEvent::ModelsListed {
            url: "http://elsewhere/v1/models".into(),
            result: Ok(vec!["stale".into()]),
        });
        assert_eq!(
            app.agent.transcript.len(),
            before,
            "a stale answer is dropped"
        );
        app.handle_event(AppEvent::ModelsListed {
            url: url.clone(),
            result: Ok(vec!["openai/gpt-4o-mini".into()]),
        });
        let last = format!("{:?}", app.agent.transcript.last().unwrap());
        assert!(last.contains("openai/gpt-4o-mini"), "{last}");
    }

    fn draft_value(app: &App) -> String {
        app.settings
            .as_ref()
            .and_then(|page| page.text.as_ref())
            .map(|draft| draft.value().to_string())
            .unwrap_or_default()
    }

    #[test]
    fn an_upgraded_user_sees_the_saved_values_before_anything_is_remembered() {
        use crate::jobs::{AppEvent, Job};
        use crate::settings::{AiProvider, PickSource, SettingId};
        let mut app = App::new(Buffer::new(), None);
        app.ai.switch_provider(AiProvider::LmStudio);
        app.ai.model = "prism-ml/bonsai-27b".into();
        assert!(app.ai.recent.is_empty());

        ai_row(&mut app, SettingId::AiServer);
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(
            app.draft_picks(),
            [("http://127.0.0.1:1234/v1".to_string(), PickSource::Default)]
        );
        // Delete on the default explains instead of editing the text.
        settings(&mut app, SettingsAction::Down);
        settings(&mut app, SettingsAction::DeleteForward);
        assert_eq!(
            app.message.as_deref(),
            Some("Only recent values can be forgotten")
        );
        assert_eq!(draft_value(&app), "http://127.0.0.1:1234/v1");
        settings(&mut app, SettingsAction::Back);

        let _ = app.take_jobs();
        ai_row(&mut app, SettingId::AiModel);
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(
            app.draft_picks(),
            [("prism-ml/bonsai-27b".to_string(), PickSource::Current)]
        );
        let job = app
            .take_jobs()
            .into_iter()
            .find(|job| matches!(job, Job::ListModels { .. }))
            .expect("LM Studio models are listed for the Model row");
        let Job::ListModels { url, .. } = job else {
            unreachable!()
        };
        assert_eq!(url, "http://127.0.0.1:1234/v1/models");
        assert!(
            app.draft_note().contains("loading models"),
            "{}",
            app.draft_note()
        );
        app.handle_event(AppEvent::ModelsListed {
            url: url.clone(),
            result: Err("connection refused".into()),
        });
        assert_eq!(
            app.draft_note(),
            "server list unavailable: connection refused"
        );
        // Opening the row again tries the server again.
        settings(&mut app, SettingsAction::Back);
        settings(&mut app, SettingsAction::Enter);
        assert!(app.draft_note().contains("loading models"));
        app.handle_event(AppEvent::ModelsListed {
            url,
            result: Ok(vec!["prism-ml/bonsai-27b".into(), "qwen/qwen3-8b".into()]),
        });
        assert_eq!(app.draft_note(), "");
        assert_eq!(
            app.draft_picks(),
            [
                ("prism-ml/bonsai-27b".to_string(), PickSource::Current),
                ("qwen/qwen3-8b".to_string(), PickSource::Server),
            ]
        );
        // Saving puts the value in the real history.
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.ai.recent_models(), ["prism-ml/bonsai-27b"]);
    }

    #[test]
    fn a_typed_server_comes_back_from_the_recent_list() {
        use crate::settings::SettingId;
        let mut app = App::new(Buffer::new(), None);
        ai_row(&mut app, SettingId::AiServer);
        for server in ["http://10.0.0.2:11434/v1", "http://10.0.0.3:11434/v1"] {
            settings(&mut app, SettingsAction::Enter);
            app.settings.as_mut().unwrap().text =
                Some(crate::settings::TextDraft::new(server.into()));
            settings(&mut app, SettingsAction::Enter);
        }
        assert_eq!(
            app.ai.recent_servers(),
            ["http://10.0.0.3:11434/v1", "http://10.0.0.2:11434/v1"]
        );
        settings(&mut app, SettingsAction::Enter);
        settings(&mut app, SettingsAction::Down);
        assert_eq!(draft_value(&app), "http://10.0.0.3:11434/v1");
        settings(&mut app, SettingsAction::Down);
        assert_eq!(draft_value(&app), "http://10.0.0.2:11434/v1");
        settings(&mut app, SettingsAction::Down);
        assert_eq!(
            draft_value(&app),
            "http://127.0.0.1:11434/v1",
            "the provider default is always offered after the recent ones"
        );
        settings(&mut app, SettingsAction::Down);
        assert_eq!(
            draft_value(&app),
            "",
            "past the end goes back to what was typed"
        );
        settings(&mut app, SettingsAction::Up);
        settings(&mut app, SettingsAction::Up);
        assert_eq!(draft_value(&app), "http://10.0.0.2:11434/v1");
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.ai.server, "http://10.0.0.2:11434/v1");
        assert_eq!(app.ai.recent_servers()[0], "http://10.0.0.2:11434/v1");
    }

    #[test]
    fn typing_filters_the_list_and_delete_forgets_a_recent_entry() {
        use crate::settings::{PickSource, SettingId};
        let mut app = App::new(Buffer::new(), None);
        for model in ["qwen3:8b", "llama3.2", "qwen2.5-coder:7b"] {
            app.ai.model = model.into();
            app.ai.remember_current();
        }
        ai_row(&mut app, SettingId::AiModel);
        settings(&mut app, SettingsAction::Enter);
        // Opening the Model row asks the server for its models, off the UI thread.
        let job = app
            .take_jobs()
            .into_iter()
            .find(|job| matches!(job, Job::ListModels { .. }))
            .expect("models job");
        let Job::ListModels { url, .. } = job else {
            unreachable!()
        };
        assert_eq!(url, "http://127.0.0.1:11434/api/tags");
        app.handle_event(AppEvent::ModelsListed {
            url,
            result: Ok(vec!["qwen3:8b".into(), "qwen3:32b".into(), "gemma3".into()]),
        });
        settings(
            &mut app,
            SettingsAction::Cursor(crate::command::LineMove::End),
        );
        while !draft_value(&app).is_empty() {
            settings(&mut app, SettingsAction::DeleteChar);
        }
        settings(&mut app, SettingsAction::Insert("QWEN".into()));
        let picks = app.draft_picks();
        assert_eq!(
            picks,
            [
                ("qwen2.5-coder:7b".to_string(), PickSource::Recent),
                ("qwen3:8b".to_string(), PickSource::Recent),
                ("qwen3:32b".to_string(), PickSource::Server),
            ]
        );
        settings(&mut app, SettingsAction::Down);
        settings(&mut app, SettingsAction::Down);
        assert_eq!(draft_value(&app), "qwen3:8b");
        settings(&mut app, SettingsAction::DeleteForward);
        assert_eq!(app.message.as_deref(), Some("Forgot qwen3:8b"));
        assert_eq!(app.ai.recent_models(), ["qwen2.5-coder:7b", "llama3.2"]);
        // The server still lists it, so it stays as a server entry.
        assert_eq!(draft_value(&app), "qwen3:8b");
        assert_eq!(app.draft_picks()[1].1, PickSource::Server);
        settings(&mut app, SettingsAction::DeleteForward);
        assert_eq!(
            app.ai.recent_models().len(),
            2,
            "a server entry is not a recent one"
        );
        assert_eq!(
            app.message.as_deref(),
            Some("Only recent values can be forgotten")
        );
        // Up past the first entry goes back to what was typed.
        settings(&mut app, SettingsAction::Up);
        settings(&mut app, SettingsAction::Up);
        assert_eq!(draft_value(&app), "QWEN");
        // Without a highlight, Delete edits the text as usual.
        settings(
            &mut app,
            SettingsAction::Cursor(crate::command::LineMove::Home),
        );
        settings(&mut app, SettingsAction::DeleteForward);
        assert_eq!(draft_value(&app), "WEN");
    }

    #[test]
    fn clear_recent_history_forgets_every_provider_list() {
        use crate::settings::{AiProvider, SettingId};
        let mut app = App::new(Buffer::new(), None);
        app.ai.model = "qwen3:8b".into();
        app.ai.remember_current();
        app.ai.switch_provider(AiProvider::OpenRouter);
        app.ai.model = "openai/gpt-4o-mini".into();
        app.ai.remember_current();
        ai_row(&mut app, SettingId::AiClearRecent);
        settings(&mut app, SettingsAction::Enter);
        assert!(app.ai.recent.is_empty());
        assert_eq!(app.message.as_deref(), Some("Forgot 2 recent values"));
        assert_eq!(app.ai.model, "openai/gpt-4o-mini", "current values stay");
        settings(&mut app, SettingsAction::Enter);
        assert_eq!(app.message.as_deref(), Some("No recent servers or models"));
    }

    #[test]
    fn an_answered_turn_puts_its_model_first() {
        let mut app = App::new(Buffer::new(), None);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.agent_tx = Some(tx);
        app.ai.model = "qwen3:8b".into();
        app.agent.prompt = "hello".into();
        app.submit_agent();
        assert!(
            app.ai.recent_models().is_empty(),
            "nothing until it answers"
        );
        let id = app.agent.turn;
        app.handle_agent(crate::agent::AgentEvent::Reply {
            id,
            text: "hi".into(),
        });
        assert_eq!(app.ai.recent_models(), ["qwen3:8b"]);
    }

    #[test]
    fn double_esc_with_nothing_to_close_opens_the_command_bar() {
        let mut app = App::new(Buffer::from_text("hi"), None);
        let t0 = std::time::Instant::now();
        app.dismiss_at(t0);
        assert_eq!(app.focus(), Focus::Editor, "one Esc does nothing");
        app.dismiss_at(t0 + std::time::Duration::from_millis(150));
        assert_eq!(app.focus(), Focus::CommandBar);
        // Esc closes the bar as before, and that Esc is not a first press.
        bar(&mut app, CommandBarAction::Close);
        assert_eq!(app.focus(), Focus::Editor);
        app.dismiss_at(t0 + std::time::Duration::from_millis(300));
        assert_eq!(app.focus(), Focus::Editor);
        // Through the real router and `handle`, two Esc presses in a row.
        let mut app = App::new(Buffer::from_text("hi"), None);
        let esc = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ));
        for _ in 0..2 {
            let action = crate::input::route(&esc, app.focus(), false).unwrap();
            assert_eq!(action, SemanticAction::Dismiss);
            app.handle(action);
        }
        assert_eq!(app.focus(), Focus::CommandBar);
    }

    #[test]
    fn an_esc_that_closed_a_popup_is_not_the_first_of_a_double_esc() {
        let mut app = App::new(Buffer::from_text("hi"), None);
        let t0 = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        app.nav.hover = Some("fn hi()".into());
        app.dismiss_at(t0);
        assert!(app.nav.hover.is_none(), "Esc still closes the hover");
        app.dismiss_at(t0 + ms(100));
        assert_eq!(app.focus(), Focus::Editor, "the closing Esc did not count");
        app.dismiss_at(t0 + ms(200));
        assert_eq!(app.focus(), Focus::CommandBar);

        // Leaving a snippet is closing something too.
        let mut app = App::new(Buffer::from_text("call(a, b)"), None);
        app.dismiss_at(t0);
        app.arm_snippet(5, &[(0, 1), (3, 4)]);
        app.dismiss_at(t0 + ms(100));
        assert!(app.nav.snippet.is_none());
        assert_eq!(app.focus(), Focus::Editor);
    }

    #[test]
    fn double_esc_needs_both_presses_inside_the_window_and_nothing_between() {
        let ms = std::time::Duration::from_millis;
        let t0 = std::time::Instant::now();
        let mut app = App::new(Buffer::from_text("hi"), None);
        app.dismiss_at(t0);
        app.dismiss_at(t0 + DOUBLE_ESC_WINDOW + ms(1));
        assert_eq!(app.focus(), Focus::Editor, "too slow");
        // The slow press starts a new pair.
        app.dismiss_at(t0 + DOUBLE_ESC_WINDOW + ms(100));
        assert_eq!(app.focus(), Focus::CommandBar);

        let mut app = App::new(Buffer::from_text("hi"), None);
        app.dismiss_at(t0);
        app.handle(SemanticAction::Move {
            movement: Movement::Right,
            extend: false,
        });
        app.dismiss_at(t0 + ms(50));
        assert_eq!(app.focus(), Focus::Editor, "another key in between resets");

        // Alt+Esc and Alt combos are not Esc presses.
        let alt = |code| {
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                code,
                crossterm::event::KeyModifiers::ALT,
            ))
        };
        assert_ne!(
            crate::input::route(&alt(crossterm::event::KeyCode::Esc), Focus::Editor, false),
            Some(SemanticAction::Dismiss)
        );
        let mut app = App::new(Buffer::from_text("hi"), None);
        app.handle(SemanticAction::Dismiss);
        // What `main.rs` does with a key no binding takes.
        let chord = alt(crossterm::event::KeyCode::Char('x'));
        match crate::input::route(&chord, Focus::Editor, false) {
            Some(action) => app.handle(action),
            None => app.note_unrouted(&chord),
        }
        app.handle(SemanticAction::Dismiss);
        assert_eq!(app.focus(), Focus::Editor);
    }

    #[test]
    fn double_esc_setting_is_an_editor_row_on_by_default_and_off_disables_it() {
        use crate::settings::{EditorPrefs, SettingId, SettingsFile};
        let (config, _config_guard) = temp_dir();
        let mut app = App::new(Buffer::from_text("hi"), None);
        app.load_appearance(&config);
        assert!(app.editor_prefs.double_esc_command_bar);
        let editor = crate::settings::sections()
            .iter()
            .find(|section| section.name == "Editor")
            .unwrap();
        let row = editor
            .items
            .iter()
            .find(|item| item.id == SettingId::DoubleEscCommandBar)
            .unwrap();
        assert_eq!(row.label, "Double Esc opens Command Bar");
        let older: SettingsFile = serde_json::from_str(r#"{"editor": {"tab_width": 2}}"#).unwrap();
        assert!(older.editor.double_esc_command_bar);
        let mut prefs = EditorPrefs::default();
        assert_eq!(prefs.choice_label(SettingId::DoubleEscCommandBar), "On");
        prefs.set_choice(SettingId::DoubleEscCommandBar, 1);
        assert_eq!(prefs.choice_token(SettingId::DoubleEscCommandBar), "off");
        prefs.reset(SettingId::DoubleEscCommandBar);
        assert!(prefs.double_esc_command_bar);

        run(&mut app, "double-esc");
        assert!(!app.editor_prefs.double_esc_command_bar);
        assert_eq!(
            app.message.as_deref(),
            Some("Double Esc opens Command Bar off")
        );
        for _ in 0..4 {
            finish_jobs(&mut app);
        }
        let saved = std::fs::read_to_string(config.join("settings.json")).unwrap();
        assert!(
            saved.contains("\"double_esc_command_bar\": false"),
            "{saved}"
        );
        let t0 = std::time::Instant::now();
        app.dismiss_at(t0);
        app.dismiss_at(t0 + std::time::Duration::from_millis(100));
        assert_eq!(app.focus(), Focus::Editor, "Off: Esc never opens the bar");
        run(&mut app, "double-esc");
        assert!(app.editor_prefs.double_esc_command_bar);
    }
}
