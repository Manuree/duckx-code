mod about;
mod agent;
mod command_bar;
mod cursor;
mod dropdown;
mod icons;
mod picker;
mod popup;
mod preview_side;
mod prompt;
mod settings;
mod sidebar;
mod snackbar;
mod status_bar;
mod viewport;

use std::io;
use std::path::Path;

use ratatui::{
    Frame, Terminal,
    backend::{Backend, TestBackend},
    buffer::CellDiffOption,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph},
};

use crate::theme::UiStyles;

use crate::app::App;
use crate::layout::{self, Divider, EditorId, Layout, Surface};

/// The only way to create a bordered panel: every border in duckx-code is rounded.
pub(crate) fn panel(title: &str) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .title(title)
}

pub struct EditorPane {
    pub id: EditorId,
    pub title: Rect,
    pub gutter: Rect,
    pub text: Rect,
}

pub struct EditorLayout {
    /// Zero-width when the sidebar is closed.
    pub sidebar: Rect,
    pub panes: Vec<EditorPane>,
    pub dividers: Vec<Divider>,
    /// The FIND/REPLACE hint row above the status line, or the floating Commands
    /// list drawn over the bottom of the windows. Zero height when neither is open.
    pub command: Rect,
    /// The diagnostic message row. Zero height when the cursor line has none.
    pub diagnostic: Rect,
    pub status: Rect,
    /// The floating assistant panel over the bottom of the windows. Zero height
    /// while it is closed.
    pub agent: Rect,
}

/// The rectangles the screen draws for `app`. Focus mode keeps only the active
/// buffer: no title, no sidebar, no other window, and no status line unless the
/// command bar, find, or replace is open.
pub fn frame_layout(app: &App, area: Rect) -> EditorLayout {
    let focus = app.focus_mode();
    // In focus mode PANE mode shows the candidate window in place of the active one.
    let shown = match app.pane_candidate() {
        Some(Surface::Editor(id)) if focus => id,
        _ => app.active_id(),
    };
    let sole = Layout::Leaf(shown);
    let mut placed = layout(
        area,
        app.explorer.open && !focus,
        app.sidebar_width(),
        if focus { &sole } else { app.layout() },
        |id| app.editor(id).tab().buffer.len_lines(),
        command_bar::mode_hint_rows(app, area.width, area.height),
        command_bar::reserved_height(app, area.width, area.height),
        if focus { 0 } else { diagnostic_rows(app) },
        app.show_diff(),
        !focus,
        !focus || app.composer_open(),
        app.agent_rows(),
    );
    for pane in &mut placed.panes {
        if app.preview(pane.id).is_some() {
            let whole = Rect::new(
                pane.title.x,
                pane.title.y,
                pane.title.width,
                pane.title.height + pane.text.height,
            );
            pane.title = Rect::new(whole.x, whole.y, whole.width, 0);
            pane.gutter = Rect::new(whole.x, whole.y, 0, whole.height);
            pane.text = whole;
        }
    }
    placed
}

impl EditorLayout {
    /// Each window's text size for scrolling: the rows above a floating panel
    /// that covers it, so the cursor line scrolls into view above the panel.
    pub fn pane_sizes(&self) -> Vec<(EditorId, u16, u16)> {
        self.panes
            .iter()
            .map(|pane| {
                let height = [self.command, self.agent]
                    .iter()
                    .filter(|panel| panel.height > 0 && panel.intersects(pane.text))
                    .map(|panel| panel.y.saturating_sub(pane.text.y).max(1))
                    .fold(pane.text.height, u16::min);
                (pane.id, pane.text.width, height)
            })
            .collect()
    }
}

/// A read-only Markdown window: a rounded panel titled with the file name, and the
/// rendered source text inside it. No cursor is drawn.
fn render_preview(
    frame: &mut Frame,
    app: &App,
    pane: &EditorPane,
    focused: bool,
    theme: &UiStyles,
) {
    let Some((_, title)) = app.preview_source(pane.id) else {
        return;
    };
    let scroll = app.preview(pane.id).map_or(0, |preview| preview.scroll);
    let border = Style::new().fg(theme.status_a_bg);
    let block = panel(&title)
        .border_style(border)
        .title_style(if focused {
            theme.title_active
        } else {
            theme.title
        })
        .style(Style::new().fg(theme.editor_fg).bg(theme.editor_bg))
        .padding(ratatui::widgets::Padding::horizontal(1));
    let inner = block.inner(pane.text);
    frame.render_widget(block, pane.text);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let Some(lines) = app.preview_lines(pane.id, inner.width) else {
        return;
    };
    let visible: Vec<Line> = lines
        .iter()
        .skip(scroll)
        .take(inner.height as usize)
        .cloned()
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
    // A thin scrollbar in the right padding column, inside the rounded border, when
    // the document is taller than the window.
    let rows = inner.height as usize;
    if lines.len() > rows && inner.right() < pane.text.right().saturating_sub(1) {
        use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};
        let track = Rect::new(inner.right(), inner.y, 1, inner.height);
        let mut state = ScrollbarState::new(lines.len().saturating_sub(rows) + 1)
            .position(scroll)
            .viewport_content_length(rows);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(None)
                .thumb_symbol("▐")
                .thumb_style(border),
            track,
            &mut state,
        );
    }
}

/// Places the windows over the whole screen above the bottom rows. The status
/// line, the diagnostic row, and the FIND/REPLACE hint row take rows of their
/// own. The Commands list (`list_rows`) and the assistant panel (`agent_rows`)
/// float: they are drawn over the bottom of the windows, just above those rows,
/// and the windows keep their full height.
pub fn layout(
    area: Rect,
    sidebar_open: bool,
    sidebar_width: u16,
    tree: &Layout,
    line_count: impl Fn(EditorId) -> usize,
    hint_rows: u16,
    list_rows: u16,
    diagnostic_rows: u16,
    diff_column: bool,
    show_title: bool,
    show_status: bool,
    agent_rows: u16,
) -> EditorLayout {
    let status_rows = if show_status { area.height.min(1) } else { 0 };
    let hint_rows = hint_rows.min(area.height.saturating_sub(status_rows));
    let diagnostic_rows = diagnostic_rows.min(area.height.saturating_sub(status_rows + hint_rows));
    let used = status_rows + hint_rows + diagnostic_rows;
    let (sidebar, editor_area) = layout::split_above(area, sidebar_open, used, sidebar_width);
    let body = area.height.saturating_sub(used);
    let floor = area.y + body;
    let list_rows = list_rows.min(body);
    // At least three rows of the windows stay in sight above the panels.
    let agent_rows = agent_rows.min(body.saturating_sub(list_rows.saturating_add(3)));
    let floating = floating_columns(area);
    let placed = tree.place(editor_area);
    let panes = placed
        .panes
        .into_iter()
        .map(|(id, area)| {
            let (title, body) = split_title(area, show_title);
            let (gutter, text) = split_gutter(body, line_count(id), diff_column);
            EditorPane {
                id,
                title,
                gutter,
                text,
            }
        })
        .collect();
    EditorLayout {
        sidebar,
        panes,
        dividers: placed.dividers,
        agent: Rect::new(
            floating.x,
            floor - list_rows - agent_rows,
            floating.width,
            agent_rows,
        ),
        command: if hint_rows > 0 {
            Rect::new(area.x, floor, area.width, hint_rows)
        } else {
            Rect::new(floating.x, floor - list_rows, floating.width, list_rows)
        },
        diagnostic: Rect::new(area.x, floor + hint_rows, area.width, diagnostic_rows),
        status: Rect::new(
            area.x,
            floor + hint_rows + diagnostic_rows,
            area.width,
            status_rows,
        ),
    }
}

/// Columns a floating panel spans: the screen width less one column on each
/// side, so the windows' edges show around it. Narrow screens use every column.
fn floating_columns(area: Rect) -> Rect {
    if area.width >= 40 {
        Rect::new(area.x + 1, area.y, area.width - 2, area.height)
    } else {
        area
    }
}

/// One row when the cursor line has a diagnostic to show above the status bar.
pub fn diagnostic_rows(app: &App) -> u16 {
    u16::from(app.cursor_diagnostic().is_some())
}

fn split_title(area: Rect, show_title: bool) -> (Rect, Rect) {
    let title_height = if show_title {
        layout::title_rows(area.height)
    } else {
        0
    };
    (
        Rect::new(area.x, area.y, area.width, title_height),
        Rect::new(
            area.x,
            area.y + title_height,
            area.width,
            area.height - title_height,
        ),
    )
}

fn split_gutter(area: Rect, line_count: usize, diff_column: bool) -> (Rect, Rect) {
    let gutter_width = (gutter_width(line_count, diff_column) as u16).min(area.width);
    (
        Rect::new(area.x, area.y, gutter_width, area.height),
        Rect::new(
            area.x + gutter_width,
            area.y,
            area.width - gutter_width,
            area.height,
        ),
    )
}

/// Number of tree rows the sidebar shows in `area`, for scrolling and paging.
/// The file tree rows inside the sidebar `area`, below the filter box and the root name.
pub fn sidebar_tree_area(area: Rect) -> Rect {
    sidebar::tree_area(area)
}

/// The tab drawn at column `x` of a window's title row `area`, as `render_title` lays it out.
pub fn tab_at(editor: &crate::app::Editor, area: Rect, x: u16) -> Option<usize> {
    if x < area.x || x >= area.right() {
        return None;
    }
    let tabs = editor.tabs();
    let room = area.width.saturating_sub(1) as usize;
    let (start, end) = visible_tabs(tabs, editor.active_index(), room);
    let offset = (x - area.x) as usize;
    let mut left = 1;
    for (index, tab) in tabs.iter().enumerate().take(end).skip(start) {
        if index > start {
            left += 2;
        }
        let width = tab_width(tab);
        if (left..left + width).contains(&offset) {
            return Some(index);
        }
        left += width;
    }
    None
}

/// How many rows the assistant panel at `area` can scroll back.
pub fn agent_max_scroll(app: &App, area: Rect) -> usize {
    agent::max_scroll(app, area)
}

/// Rows of the Commands list in `area` (`layout.command`) and the first command shown,
/// as the dropdown draws them, for a click on the list.
pub fn command_list_rows(app: &App, area: Rect) -> Option<(Rect, usize)> {
    let bar = app.command_bar.as_ref()?;
    if area.width < 6 || area.height < 3 {
        return None;
    }
    let len = match app.workspace_choices() {
        Some(rows) => rows.len(),
        None => crate::command::suggestions(
            &bar.input,
            app.recent_for(bar.context),
            bar.context,
            bar.files,
        )
        .len(),
    };
    let inner = Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2);
    let selected = bar.selected.min(len.saturating_sub(1));
    let start = dropdown::window_start(selected, len, inner.height as usize);
    Some((inner, start))
}

pub fn sidebar_tree_height(area: Rect) -> usize {
    sidebar::tree_area(area).height as usize
}

fn render_title(
    frame: &mut Frame,
    editor: &crate::app::Editor,
    area: Rect,
    focused: bool,
    theme: &UiStyles,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let active = editor.active_index();
    let tabs = editor.tabs();
    let room = area.width.saturating_sub(1) as usize;
    let (start, end) = visible_tabs(tabs, active, room);
    let mut spans = Vec::new();
    if start > 0 {
        spans.push(Span::styled("‹", theme.dim));
    } else {
        spans.push(Span::styled(" ", title_style(focused, true, theme)));
    }
    for (index, tab) in tabs.iter().enumerate().take(end).skip(start) {
        if index > start {
            spans.push(Span::styled("  ", theme.dim));
        }
        let selected = index == active;
        let style = title_style(focused, selected, theme);
        if let Some((icon, color)) = icons::known_file_icon(tab.path.as_deref()) {
            spans.push(Span::styled(icon, style.fg(color)));
            spans.push(Span::styled(" ", style));
        }
        let mut name = buffer_name(tab.path.as_deref());
        if tab.dirty {
            name.push_str(" [+]");
        }
        spans.push(Span::styled(name, style));
    }
    if end < tabs.len() {
        spans.push(Span::styled(" ›", theme.dim));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(theme.title), area);
}

fn title_style(pane_focused: bool, selected: bool, theme: &UiStyles) -> Style {
    if selected && pane_focused {
        theme.title_active
    } else if selected {
        theme.title
    } else {
        theme.dim
    }
}

/// Inclusive-exclusive range of tabs that fit in `room` columns, always including the active one.
fn visible_tabs(tabs: &[crate::app::Tab], active: usize, room: usize) -> (usize, usize) {
    if tabs.is_empty() {
        return (0, 0);
    }
    let widths: Vec<usize> = tabs.iter().map(tab_width).collect();
    let mut start = 0;
    let mut end = tabs.len();
    loop {
        let right = if end < tabs.len() { 2 } else { 0 };
        let gaps = (end - start).saturating_sub(1) * 2;
        let total = widths[start..end].iter().sum::<usize>() + gaps + right;
        if total <= room || end - start <= 1 {
            break;
        }
        let left_dist = active.saturating_sub(start);
        let right_dist = end.saturating_sub(active + 1);
        if right_dist > left_dist {
            end -= 1;
        } else if start < active {
            start += 1;
        } else {
            end -= 1;
        }
    }
    (start, end)
}

fn tab_width(tab: &crate::app::Tab) -> usize {
    use unicode_width::UnicodeWidthStr;
    let mut width = buffer_name(tab.path.as_deref()).width();
    if tab.dirty {
        width += " [+]".width();
    }
    if icons::known_file_icon(tab.path.as_deref()).is_some() {
        width += 2;
    }
    width
}

fn buffer_name(path: Option<&Path>) -> String {
    path.and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "[No Name]".to_string())
}

/// The PANE mode title on the candidate's border.
pub const PANE_SELECT_TITLE: &str = " ▸ select ";

/// PANE mode: a bold amber rounded border, titled `▸ select`, drawn over the
/// candidate window's edge cells. Its contents stay as they are. The window that
/// still has focus keeps its normal look, so "here" and "going there" differ.
fn render_pane_candidate(frame: &mut Frame, app: &App, layout: &EditorLayout, theme: &UiStyles) {
    let Some(candidate) = app.pane_candidate() else {
        return;
    };
    let area = match candidate {
        Surface::Sidebar => layout.sidebar,
        Surface::Agent => layout.agent,
        Surface::Editor(id) => match layout.panes.iter().find(|pane| pane.id == id) {
            Some(pane) => Rect::new(
                pane.title.x.min(pane.gutter.x),
                pane.title.y,
                pane.title.width.max(pane.gutter.width + pane.text.width),
                pane.title.height + pane.text.height,
            ),
            None => return,
        },
    };
    if area.width < 2 || area.height < 2 {
        return;
    }
    let accent = Style::new()
        .fg(theme.diagnostic_warning)
        .add_modifier(ratatui::style::Modifier::BOLD);
    let block = panel(PANE_SELECT_TITLE)
        .border_style(accent)
        .title_style(accent);
    frame.render_widget(block, area);
}

fn render_divider(frame: &mut Frame, divider: &Divider, theme: &UiStyles) {
    use ratatui::text::Line;
    use ratatui::widgets::Paragraph;

    let glyph = if divider.vertical { "│" } else { "─" };
    let lines: Vec<Line> = (0..divider.area.height)
        .map(|_| Line::styled(glyph.repeat(divider.area.width as usize), theme.dim))
        .collect();
    frame.render_widget(Paragraph::new(lines), divider.area);
}

fn gutter_width(line_count: usize, diff_column: bool) -> usize {
    line_count.to_string().len().max(3) + 2 + usize::from(diff_column)
}

/// Paint one frame. The block cursor is a reversed cell, so the terminal
/// cursor stays hidden and a changed cell cannot catch it.
pub fn draw<B: Backend>(terminal: &mut Terminal<B>, app: &App) -> io::Result<()> {
    terminal.hide_cursor().map_err(backend_error)?;
    terminal
        .draw(|frame| render(frame, app))
        .map_err(backend_error)?;
    Ok(())
}

/// ratatui 0.30 gives each backend its own error type.
fn backend_error(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

/// The cells left empty on each side of the screen.
///
/// Settings → Appearance → Edge margin, with a size for each side (Edge margin
/// top, bottom, left, right; `edge-margin-size`). With it on, the whole UI is laid
/// out in the screen shrunk by those cells, and the ring of cells left is filled
/// with the editor background. A terminal such as Rex that colors its pane header
/// and padding from the top and bottom rows then sees one color there, as long
/// as the top and bottom margins are at least 1 cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EdgeMargins {
    pub top: u16,
    pub bottom: u16,
    pub left: u16,
    pub right: u16,
}

impl EdgeMargins {
    pub fn is_none(self) -> bool {
        self == Self::default()
    }
}

/// The largest size of one side, as Settings and `edge-margin-size` allow.
pub const EDGE_MARGIN_MAX: u16 = 5;
/// Narrowest screen, and narrowest UI, that keeps the edge margin.
pub const EDGE_MARGIN_MIN_WIDTH: u16 = 20;
/// Shortest screen, and shortest UI, that keeps the edge margin.
pub const EDGE_MARGIN_MIN_HEIGHT: u16 = 8;

/// Shrink the larger of two opposite margins, one cell at a time, until the
/// inner size is at least `min`. When they are equal, the second (bottom or
/// right) gives way first.
fn shrink_axis(first: &mut u16, second: &mut u16, size: u16, min: u16) {
    while size.saturating_sub(*first + *second) < min && *first + *second > 0 {
        if *second >= *first {
            *second -= 1;
        } else {
            *first -= 1;
        }
    }
}

/// The margins in effect for a `width` by `height` screen. Off, or on a screen
/// under 20 by 8, there is none. Otherwise each side's size, shrunk as needed so
/// the UI keeps at least 20 by 8 cells.
pub fn edge_margins(prefs: &crate::settings::EditorPrefs, width: u16, height: u16) -> EdgeMargins {
    if !prefs.edge_margin || width < EDGE_MARGIN_MIN_WIDTH || height < EDGE_MARGIN_MIN_HEIGHT {
        return EdgeMargins::default();
    }
    let mut m = EdgeMargins {
        top: prefs.edge_margin_top.min(EDGE_MARGIN_MAX),
        bottom: prefs.edge_margin_bottom.min(EDGE_MARGIN_MAX),
        left: prefs.edge_margin_left.min(EDGE_MARGIN_MAX),
        right: prefs.edge_margin_right.min(EDGE_MARGIN_MAX),
    };
    shrink_axis(&mut m.top, &mut m.bottom, height, EDGE_MARGIN_MIN_HEIGHT);
    shrink_axis(&mut m.left, &mut m.right, width, EDGE_MARGIN_MIN_WIDTH);
    m
}

/// The part of a `width` by `height` screen the UI is laid out in, from (0, 0).
pub fn content_area(margins: EdgeMargins, width: u16, height: u16) -> Rect {
    Rect::new(
        0,
        0,
        width.saturating_sub(margins.left + margins.right),
        height.saturating_sub(margins.top + margins.bottom),
    )
}

pub fn render(frame: &mut Frame, app: &App) {
    let full = frame.area();
    let margins = edge_margins(&app.editor_prefs, full.width, full.height);
    if margins.is_none() {
        render_content(frame, app);
        return;
    }
    // Everything below lays out from (0, 0) in the smaller area, so the UI draws
    // into a buffer of that size, which is then copied `left` and `top` cells in.
    // The margin is the editor background, blank.
    let theme = *app.styles();
    frame.render_widget(
        Block::new().style(Style::new().fg(theme.editor_fg).bg(theme.editor_bg)),
        full,
    );
    let inner = content_area(margins, full.width, full.height);
    let mut offscreen =
        Terminal::new(TestBackend::new(inner.width, inner.height)).expect("an in-memory terminal");
    offscreen
        .draw(|inner_frame| render_content(inner_frame, app))
        .expect("an in-memory terminal draws");
    let source = offscreen.backend().buffer();
    let target = frame.buffer_mut();
    for y in 0..inner.height {
        for x in 0..inner.width {
            target[(full.x + margins.left + x, full.y + margins.top + y)] = source[(x, y)].clone();
        }
    }
}

fn render_content(frame: &mut Frame, app: &App) {
    cursor::clear();
    let area = frame.area();
    let theme = *app.styles();
    frame.render_widget(
        Block::new().style(Style::new().fg(theme.editor_fg).bg(theme.editor_bg)),
        area,
    );
    let layout = frame_layout(app, area);
    let focus = app.focus();
    let editor_focused = focus == crate::action::Focus::Editor
        || focus == crate::action::Focus::CompletionPopup
        || focus == crate::action::Focus::ActionMenu
        || (focus == crate::action::Focus::LayoutMenu
            && app
                .layout_menu_view()
                .is_some_and(|menu| menu.target == crate::app::ConvertTarget::Editor));
    let mut active_text = None;
    let mut editor_cursor = None;
    for pane in &layout.panes {
        let editor = app.editor(pane.id);
        let focused = editor_focused && editor.id == app.active_id();
        if app.preview(pane.id).is_some() {
            render_preview(frame, app, pane, focused, &theme);
            continue;
        }
        render_title(frame, editor, pane.title, focused, &theme);
        let start = editor.tab().view.scroll_y;
        let end = start + pane.text.height as usize;
        let semantic = editor
            .tab()
            .path
            .as_ref()
            .map(|path| app.semantic.get(path))
            .unwrap_or(&[]);
        let highlights = editor.tab().highlights(start, end, semantic);
        let diagnostics = editor.tab().diagnostic_spans(&app.diagnostics, start, end);
        let bracket_colors = if app.editor_prefs.colorize_brackets {
            editor.tab().bracket_colors(start, end)
        } else {
            Vec::new()
        };
        // Like Neovim's matchparen, only the window with focus shows the pair.
        let bracket_match = (app.editor_prefs.match_brackets && focused)
            .then(|| editor.tab().bracket_match(start, end))
            .flatten();
        // Modeless off: the cursor line number takes the mode color.
        let mut pane_theme = theme;
        if focused && let Some(color) = app.mode_color() {
            pane_theme.gutter_active = pane_theme.gutter_active.fg(color);
        }
        viewport::render(
            frame,
            &editor.tab().buffer,
            editor.tab().view,
            pane.gutter,
            pane.text,
            focused,
            &pane_theme,
            &app.appearance.syntax,
            viewport::Decorations {
                highlights: &highlights,
                diagnostics: &diagnostics,
                bracket_colors: &bracket_colors,
                bracket_match,
            },
            app.show_diff(),
            editor.tab().file_diff(),
        );
        if editor.id == app.active_id() {
            active_text = Some(pane.text);
        }
        editor_cursor = editor_cursor.or(cursor::position());
    }
    popup::render(frame, app, active_text, &theme);
    for divider in &layout.dividers {
        render_divider(frame, divider, &theme);
    }
    if app.explorer.open {
        sidebar::render(
            frame,
            &app.explorer,
            layout.sidebar,
            &theme,
            app.explorer_filter_cursor(),
        );
    }
    render_pane_candidate(frame, app, &layout, &theme);
    if (app.find_mode.is_some() || app.replace_mode.is_some()) && layout.command.height > 0 {
        command_bar::render_mode_hint(frame, app, layout.command);
    } else if layout.command.height > 0 {
        command_bar::render(frame, app, layout.command);
    }
    if layout.agent.height > 0 {
        agent::render(frame, app, layout.agent);
    }
    hide_covered_cursor(editor_cursor, &[layout.command, layout.agent]);
    popup::render_layout_menu(frame, app, active_text, layout.agent, &theme);
    if layout.diagnostic.height > 0 {
        status_bar::render_diagnostic(frame, app, layout.diagnostic);
    }
    if layout.status.height > 0 {
        status_bar::render(frame, app, layout.status);
    }
    let above_status = Rect {
        height: area.height - layout.status.height,
        ..area
    };
    settings::render(frame, app, above_status);
    about::render(frame, app, above_status);
    picker::render(frame, app, above_status);
    preview_side::render(frame, app, above_status);
    prompt::render(frame, app, above_status);
    // Above a floating panel when one is open, so the assistant's ctx counter
    // and the Commands list stay visible.
    let floor = if layout.agent.height > 0 {
        layout.agent.y
    } else if layout.command.height > 0 {
        layout.command.y
    } else if layout.diagnostic.height > 0 {
        layout.diagnostic.y
    } else if layout.status.height > 0 {
        layout.status.y
    } else {
        area.bottom()
    };
    snackbar::render(frame, app, area, floor);
    if app
        .modal_input()
        .is_some_and(|state| state.key_list.is_some())
    {
        command_bar::render_key_list(frame, app, area, floor);
    }
    paint_block_cursor(frame, cursor_look(app, editor_cursor));
}

/// How the editor cursor is painted. Modeless on, and every surface but an editor
/// with Modeless off, keep the reversed block.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CursorLook {
    Block,
    /// Insert: an underline in the Insert color, so typing never hides a character.
    Underline(ratatui::style::Color),
    /// Visual: a block in the Visual color.
    Colored(Style),
}

fn cursor_look(app: &App, editor_cursor: Option<(u16, u16)>) -> CursorLook {
    let Some(state) = app.modal_input() else {
        return CursorLook::Block;
    };
    if state.key_list.is_some() || editor_cursor.is_none() || cursor::position() != editor_cursor {
        return CursorLook::Block;
    }
    let theme = app.styles();
    match state.mode {
        crate::modal::EditMode::Normal => CursorLook::Block,
        crate::modal::EditMode::Insert => CursorLook::Underline(theme.status_insert_bg),
        crate::modal::EditMode::Visual { .. } => CursorLook::Colored(theme.status_visual),
    }
}

/// The editor's cursor is not painted through a floating panel drawn over it.
/// A cursor the panel placed itself (its prompt) has moved, so it stays.
fn hide_covered_cursor(editor_cursor: Option<(u16, u16)>, panels: &[Rect]) {
    let Some((x, y)) = editor_cursor else {
        return;
    };
    let covered = panels.iter().any(|panel| {
        panel.height > 0 && x >= panel.x && x < panel.right() && y >= panel.y && y < panel.bottom()
    });
    if covered && cursor::position() == Some((x, y)) {
        cursor::clear();
    }
}

/// Reverse the recorded cell. A wide character keeps its glyph in the previous
/// cell, and an empty cell gets a space so the block is visible past the text.
fn paint_block_cursor(frame: &mut Frame, look: CursorLook) {
    let Some((x, y)) = cursor::position() else {
        return;
    };
    let buf = frame.buffer_mut();
    let area = buf.area;
    if x < area.x || y < area.y || x >= area.right() || y >= area.bottom() {
        return;
    }
    let x = if buf[(x, y)].diff_option == CellDiffOption::Skip && x > area.x {
        x - 1
    } else {
        x
    };
    let cell = &mut buf[(x, y)];
    if cell.symbol().is_empty() {
        cell.set_symbol(" ");
    }
    match look {
        CursorLook::Block => {
            cell.set_style(Style::new().add_modifier(Modifier::REVERSED));
        }
        CursorLook::Underline(color) => {
            cell.set_style(
                Style::new()
                    .fg(color)
                    .underline_color(color)
                    .add_modifier(Modifier::UNDERLINED | Modifier::BOLD),
            );
        }
        CursorLook::Colored(style) => {
            cell.set_style(style);
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use std::path::PathBuf;

    use crate::action::{AgentAction, CommandBarAction, SemanticAction, SidebarAction};
    use crate::buffer::Buffer;
    use crate::explorer::{Explorer, FileEntry};
    use crate::jobs::AppEvent;
    use crate::services::git::GitStatus;

    fn draw(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The status-bar hints of a modal app: the last line's text and the cells
    /// drawn bold in the mode color (the letters to press).
    fn hint_row(app: &App, width: u16, height: u16) -> (String, String) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        let y = height - 1;
        let mark_fg = app.mode_color();
        let text: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
        let marked: String = (0..width)
            .map(|x| {
                let cell = &buffer[(x, y)];
                let on = cell.modifier.contains(ratatui::style::Modifier::BOLD)
                    && mark_fg.is_some_and(|color| cell.fg == color);
                if on { cell.symbol() } else { " " }.to_string()
            })
            .collect();
        assert!(
            (0..width).all(|x| {
                let cell = &buffer[(x, y)];
                let marked = cell.modifier.contains(ratatui::style::Modifier::BOLD)
                    && mark_fg.is_some_and(|color| cell.fg == color);
                !marked || !cell.modifier.contains(ratatui::style::Modifier::UNDERLINED)
            }),
            "hint letters must not be underlined"
        );
        (text, marked)
    }

    #[test]
    fn the_hint_row_marks_the_letters_to_press_in_both_key_styles() {
        let mut app = App::new(Buffer::from_text("one two\n"), None);
        app.editor_prefs.modeless = false;
        app.handle(SemanticAction::Deselect);
        assert!(app.mode_hints_shown());
        let (text, marked) = hint_row(&app, 120, 12);
        assert!(text.contains("insert"), "{text}");
        assert!(text.contains("dd cut line"), "{text}");
        let marked: String = marked.split_whitespace().collect();
        assert!(marked.starts_with("ivVdd"), "{marked}");
        // Hints sit in the status bar after the mode badge, not on a row above it.
        let normal = text.find("NORMAL").expect(text.as_str());
        let insert = text.find("insert").expect(text.as_str());
        assert!(normal < insert, "{text}");

        app.editor_prefs.key_style = crate::modal::KeyStyle::Mnemonic;
        app.handle(SemanticAction::Deselect);
        let (text, marked) = hint_row(&app, 120, 12);
        assert!(
            text.contains("insert  select  copy  x cut  paste"),
            "{text}"
        );
        let marked: String = marked.split_whitespace().collect();
        // i(nsert) s(elect) c(opy), the fallback key x, p(aste) u(ndo) r(edo) f(ind) : ?
        assert_eq!(marked, "iscxpurf:?", "{text}");
    }

    #[test]
    fn mode_hints_sit_in_the_status_bar_and_give_the_editor_its_row_back() {
        let mut app = App::new(Buffer::from_text("one two\n"), None);
        app.editor_prefs.modeless = false;
        app.handle(SemanticAction::Deselect);
        app.branch = Some("master".into());
        let screen = draw(&app, 120, 8);
        let lines: Vec<&str> = screen.lines().collect();
        let status = lines.last().unwrap();
        let above = lines[lines.len() - 2];
        assert!(status.contains("NORMAL"), "{screen}");
        assert!(status.contains("insert"), "{screen}");
        assert!(status.contains("master"), "{screen}");
        assert!(lines[0].contains("[No Name]"), "{screen}");
        assert!(!status.contains("[No Name]"), "{status}");
        assert!(
            status.find("NORMAL").unwrap() < status.find("insert").unwrap(),
            "{status}"
        );
        assert!(
            status.find("insert").unwrap() < status.find("master").unwrap(),
            "{status}"
        );
        assert!(!status.contains("4 LF"), "{status}");
        assert!(
            !above.contains("insert"),
            "hints must not take a row of their own: {screen}"
        );
    }

    #[test]
    fn pending_prefix_hints_replace_the_mode_hints_in_the_status_bar() {
        let mut app = App::new(Buffer::from_text("one two\n"), None);
        app.editor_prefs.modeless = false;
        app.editor_prefs.key_style = crate::modal::KeyStyle::Mnemonic;
        app.handle(SemanticAction::Deselect);
        app.modal_state.pending = Some("c".into());
        let (text, marked) = hint_row(&app, 120, 8);
        assert!(text.contains("NORMAL"), "{text}");
        assert!(text.contains("c "), "{text}");
        assert!(text.contains("copy line"), "{text}");
        assert!(text.contains("copy word"), "{text}");
        assert!(!text.contains("insert"), "{text}");
        let marked: String = marked.split_whitespace().collect();
        assert!(marked.contains("l"), "{marked} {text}");
    }

    #[test]
    fn visual_mode_hints_sit_after_the_visual_badge() {
        let mut app = App::new(Buffer::from_text("one two\n"), None);
        app.editor_prefs.modeless = false;
        app.handle(SemanticAction::Deselect);
        app.modal_state.mode = crate::modal::EditMode::Visual { line: false };
        let (text, marked) = hint_row(&app, 120, 8);
        assert!(text.contains("VISUAL"), "{text}");
        assert!(!text.contains("NORMAL"), "{text}");
        assert!(text.contains("insert"), "{text}");
        assert!(text.contains("delete (cut)"), "{text}");
        assert!(text.contains("yank (copy)"), "{text}");
        assert!(!text.contains("[No Name]"), "{text}");
        assert!(
            text.find("VISUAL").unwrap() < text.find("insert").unwrap(),
            "{text}"
        );
        assert!(
            text.find("insert").unwrap() < text.find("delete (cut)").unwrap(),
            "{text}"
        );
        let marked: String = marked.split_whitespace().collect();
        assert!(!marked.is_empty(), "{marked} {text}");
    }

    #[test]
    fn inside_nest_hints_replace_the_visual_row_after_si() {
        let mut app = App::new(Buffer::from_text("{[(x)]}\n"), None);
        app.editor_prefs.modeless = false;
        app.handle(SemanticAction::Deselect);
        let at = app.buffer().rope().chars().position(|c| c == 'x').unwrap();
        app.buffer_mut().move_to(at, false);
        app.modal_state.mode = crate::modal::EditMode::Visual { line: false };
        app.handle(SemanticAction::Modal(crate::modal::ModalAction::Run(
            crate::command::CommandId::SelectInside,
        )));
        assert!(app.inside_nest_active());
        let (text, _) = hint_row(&app, 120, 8);
        assert!(text.contains("VISUAL"), "{text}");
        assert!(text.contains("→ outer"), "{text}");
        assert!(text.contains("← inner"), "{text}");
        assert!(!text.contains("insert over"), "{text}");
        // The nest hint is shown even when Mode hints is off.
        app.editor_prefs.mode_hints = false;
        let (text, _) = hint_row(&app, 120, 8);
        assert!(text.contains("→ outer"), "{text}");
        assert!(text.contains("← inner"), "{text}");
    }

    #[test]
    fn mode_hints_off_keeps_the_status_bar_without_hints() {
        let mut app = App::new(Buffer::from_text("one two\n"), None);
        app.editor_prefs.modeless = false;
        app.editor_prefs.mode_hints = false;
        app.handle(SemanticAction::Deselect);
        app.branch = Some("master".into());
        let screen = draw(&app, 80, 8);
        let lines: Vec<&str> = screen.lines().collect();
        let status = lines.last().unwrap();
        let above = lines[lines.len() - 2];
        assert!(status.contains("NORMAL"), "{status}");
        assert!(status.contains("master"), "{status}");
        assert!(lines[0].contains("[No Name]"), "{screen}");
        assert!(!status.contains("[No Name]"), "{status}");
        assert!(!status.contains("insert"), "{status}");
        assert!(!status.contains("4 LF"), "{status}");
        assert!(!above.contains("insert"), "{screen}");
        assert!(
            status.find("NORMAL").unwrap() < status.find("master").unwrap(),
            "{status}"
        );
    }

    #[test]
    fn modeless_on_moves_the_branch_right_and_drops_encoding() {
        let mut app = App::new(Buffer::from_text("one two\n"), None);
        assert!(app.editor_prefs.modeless);
        app.branch = Some("master".into());
        let screen = draw(&app, 80, 8);
        let lines: Vec<&str> = screen.lines().collect();
        let status = lines.last().unwrap();
        assert!(status.contains("NORMAL"), "{status}");
        assert!(status.contains("master"), "{status}");
        assert!(lines[0].contains("[No Name]"), "{screen}");
        assert!(!status.contains("[No Name]"), "{status}");
        assert!(!status.contains("insert"), "{status}");
        assert!(!status.contains("4 LF"), "{status}");
        assert!(
            status.find("NORMAL").unwrap() < status.find("master").unwrap(),
            "{status}"
        );
    }

    #[test]
    fn narrow_status_bar_drops_trailing_hints() {
        let mut app = App::new(Buffer::from_text("one two\n"), None);
        app.editor_prefs.modeless = false;
        app.handle(SemanticAction::Deselect);
        let screen = draw(&app, 48, 8);
        let lines: Vec<&str> = screen.lines().collect();
        let (wide, _) = hint_row(&app, 120, 8);
        assert!(wide.contains("insert"), "{wide}");
        assert!(wide.contains("? keys"), "{wide}");
        let (narrow, _) = hint_row(&app, 48, 8);
        assert!(narrow.contains("NORMAL"), "{narrow}");
        assert!(!narrow.contains("[No Name]"), "{narrow}");
        assert!(!narrow.contains("4 LF"), "{narrow}");
        assert!(lines[0].contains("[No Name]"), "{screen}");
        // At this width the full hint list cannot fit; trailing items drop.
        assert!(
            !narrow.contains("yy copy line") || !narrow.contains("? keys"),
            "{narrow}"
        );
    }

    #[test]
    fn dirty_file_keeps_its_modified_marker_on_the_tab_title() {
        let mut app = App::new(Buffer::from_text("hi"), Some("src/main.rs".into()));
        app.editor_prefs.modeless = false;
        app.handle(SemanticAction::Deselect);
        app.handle(SemanticAction::InsertChar('!'));
        let screen = draw(&app, 80, 8);
        let lines: Vec<&str> = screen.lines().collect();
        let status = lines.last().unwrap();
        assert!(lines[0].contains("main.rs [+]"), "{screen}");
        assert!(status.contains("NORMAL"), "{screen}");
        assert!(status.contains("insert"), "{screen}");
        assert!(!status.contains("main.rs"), "{status}");
        assert!(!status.contains("[+]"), "{status}");
        assert!(!status.contains("4 LF"), "{status}");
    }

    #[cfg(not(windows))]
    #[test]
    fn the_convert_keyboard_list_is_a_rounded_dropdown_under_the_selection() {
        use crate::action::SemanticAction;
        let mut app = App::new(crate::buffer::Buffer::from_text("ouj8nv8ezbf"), None);
        app.handle(SemanticAction::SelectAll);
        app.handle(SemanticAction::ConvertKeyboard);
        let screen = draw(&app, 80, 12);
        let lines: Vec<&str> = screen.lines().collect();
        let top = lines
            .iter()
            .position(|line| line.contains("╭Convert to"))
            .unwrap_or_else(|| panic!("{screen}"));
        assert!(lines[top + 1].contains("› Thai (Kedmanee)"), "{screen}");
        // A wide cluster (`คำ`) leaves its second cell blank in the test buffer.
        assert!(lines[top + 1].contains("นี่คือคำ"), "{screen}");
        assert!(
            lines[top + 2].contains("╰") && lines[top + 2].contains("enter esc"),
            "{screen}"
        );
        assert!(lines[top + 2].contains("╯"), "{screen}");
    }

    fn numbered(lines: usize) -> App {
        let text: String = (1..=lines).map(|n| format!("line {n}\n")).collect();
        let mut app = App::new(Buffer::from_text(&text), None);
        app.set_screen_size(80, 24);
        app
    }

    fn open_agent(app: &mut App) {
        app.agent.open = true;
        app.agent.focused = true;
    }

    #[test]
    fn the_windows_keep_their_height_under_the_floating_panels() {
        let area = Rect::new(0, 0, 80, 24);
        let mut app = numbered(40);
        let closed = frame_layout(&app, area).panes[0].text;

        app.handle(SemanticAction::OpenCommandBar);
        let placed = frame_layout(&app, area);
        assert_eq!(placed.panes[0].text, closed, "the Commands list floats");
        assert!(placed.command.height > 2);
        assert_eq!(
            placed.command.bottom(),
            placed.status.y,
            "just above the status bar"
        );
        assert!(placed.command.y < closed.bottom(), "it covers the buffer");
        assert_eq!((placed.command.x, placed.command.width), (1, 78));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Close));

        open_agent(&mut app);
        let placed = frame_layout(&app, area);
        assert_eq!(placed.panes[0].text, closed, "the assistant floats");
        assert!(placed.agent.height >= 4);
        assert_eq!(placed.agent.bottom(), placed.status.y);
        assert!(placed.agent.y < closed.bottom());
        assert_eq!((placed.agent.x, placed.agent.width), (1, 78));
    }

    #[test]
    fn the_floating_assistant_is_drawn_over_the_buffer_with_rounded_corners() {
        let mut app = numbered(40);
        open_agent(&mut app);
        let placed = frame_layout(&app, Rect::new(0, 0, 80, 24));
        let screen = draw(&app, 80, 24);
        let lines = rows(&screen);
        let top = lines[placed.agent.y as usize];
        let bottom = lines[placed.agent.bottom() as usize - 1];
        assert!(
            top.starts_with(" ╭") && top.trim_end().ends_with('╮'),
            "{screen}"
        );
        assert!(
            bottom.starts_with(" ╰") && bottom.trim_end().ends_with('╯'),
            "{screen}"
        );
        let covered = placed.agent.y as usize - 1;
        assert!(
            lines[covered].contains("line "),
            "rows above stay: {screen}"
        );
        for row in &lines[placed.agent.y as usize..placed.agent.bottom() as usize] {
            assert!(
                !row.contains("line "),
                "the buffer is cleared under it: {screen}"
            );
        }
    }

    #[test]
    fn the_floating_commands_list_is_drawn_over_the_buffer() {
        let mut app = numbered(40);
        app.handle(SemanticAction::OpenCommandBar);
        let placed = frame_layout(&app, Rect::new(0, 0, 80, 24));
        let screen = draw(&app, 80, 24);
        let lines = rows(&screen);
        assert!(
            lines[placed.command.y as usize].starts_with(" ╭ Commands"),
            "{screen}"
        );
        assert!(
            lines[placed.command.y as usize - 1].contains("line "),
            "{screen}"
        );
        assert!(
            rows(&screen).last().unwrap().contains("COMMAND"),
            "{screen}"
        );
    }

    #[test]
    fn the_editor_cursor_is_not_painted_through_a_floating_panel() {
        cursor::place(10, 20);
        hide_covered_cursor(Some((10, 20)), &[Rect::new(1, 16, 78, 7)]);
        assert_eq!(cursor::position(), None, "covered: hidden");

        cursor::place(10, 5);
        hide_covered_cursor(Some((10, 5)), &[Rect::new(1, 16, 78, 7)]);
        assert_eq!(cursor::position(), Some((10, 5)), "above the panel: kept");

        cursor::place(4, 21);
        hide_covered_cursor(Some((10, 20)), &[Rect::new(1, 16, 78, 7)]);
        assert_eq!(
            cursor::position(),
            Some((4, 21)),
            "the panel's own cursor wins"
        );

        // The assistant prompt owns the only block cursor on screen.
        let mut app = numbered(40);
        open_agent(&mut app);
        let placed = frame_layout(&app, Rect::new(0, 0, 80, 24));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let reversed: Vec<(u16, u16)> = (0..24u16)
            .flat_map(|y| (0..80u16).map(move |x| (x, y)))
            .filter(|&(x, y)| buffer[(x, y)].modifier.contains(Modifier::REVERSED))
            .collect();
        assert_eq!(reversed.len(), 1, "{reversed:?}");
        let (x, y) = reversed[0];
        assert!(placed.agent.contains(ratatui::layout::Position::new(x, y)));
    }

    #[test]
    fn the_cursor_line_scrolls_above_an_open_panel() {
        let mut app = numbered(60);
        for _ in 0..19 {
            app.handle(SemanticAction::Move {
                movement: crate::buffer::Movement::Down,
                extend: false,
            });
        }
        let area = Rect::new(0, 0, 80, 24);
        app.resize_panes(&frame_layout(&app, area).pane_sizes());
        let before = app.editor(app.active_id()).tab().view.scroll_y;

        open_agent(&mut app);
        let placed = frame_layout(&app, area);
        let sizes = placed.pane_sizes();
        let text = placed.panes[0].text;
        assert_eq!(
            sizes[0].2,
            placed.agent.y - text.y,
            "only the rows above the panel"
        );
        app.resize_panes(&sizes);
        let tab = app.editor(app.active_id()).tab();
        assert!(
            tab.view.scroll_y > before,
            "the view scrolled for the panel"
        );
        let row = tab.buffer.cursor_line_col().0 - tab.view.scroll_y;
        assert!(
            text.y + (row as u16) < placed.agent.y,
            "cursor row {row} is above the panel"
        );

        app.agent.focused = false;
        let placed = frame_layout(&app, area);
        assert_eq!(placed.agent.height, 0, "the panel only shows while focused");
        assert_eq!(placed.pane_sizes()[0].2, text.height);
    }

    #[test]
    fn a_notice_sits_above_the_floating_commands_list() {
        let mut app = numbered(5);
        app.handle(SemanticAction::OpenCommandBar);
        app.snackbar = Some(crate::app::Snackbar {
            text: "Saved".into(),
            kind: crate::app::NoticeKind::Success,
            title: crate::app::NoticeKind::Success.title(),
            assistant: false,
            until: std::time::Instant::now() + std::time::Duration::from_secs(4),
        });
        let placed = frame_layout(&app, Rect::new(0, 0, 80, 24));
        let screen = draw(&app, 80, 24);
        let note = rows(&screen)
            .iter()
            .rposition(|row| row.contains("╰") && !row.contains("esc"))
            .unwrap_or_else(|| panic!("{screen}"));
        assert!((note as u16) < placed.command.y, "{screen}");
    }

    #[test]
    fn assistant_panel_uses_rounded_corners() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.agent.transcript.push(crate::agent::TranscriptLine {
            user: true,
            text: "rename greet".into(),
        });
        app.set_screen_size(80, 24);
        let screen = draw(&app, 80, 24);
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(
                screen.contains(corner),
                "missing rounded corner {corner}\n{screen}"
            );
        }
        assert!(screen.contains("ready"), "{screen}");
        assert!(!screen.contains("Assistant ·"), "{screen}");
        assert!(screen.contains("fn main"), "{screen}");
    }

    #[test]
    fn plan_mode_titles_the_panel_and_paints_its_rounded_border_yellow() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.set_screen_size(80, 24);
        for (mode, title, color) in [
            (
                crate::agent::AgentMode::Plan,
                "ready : plan",
                app.styles().diagnostic_warning,
            ),
            (
                crate::agent::AgentMode::Ask,
                "ready : ask",
                app.styles().diagnostic_info,
            ),
        ] {
            app.agent.mode = mode;
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal.draw(|frame| render(frame, &app)).unwrap();
            let buffer = terminal.backend().buffer();
            let screen = draw(&app, 80, 24);
            assert!(screen.contains(title), "{screen}");
            let (x, y) = (0..24u16)
                .flat_map(|y| (0..80u16).map(move |x| (x, y)))
                .filter(|&(x, y)| buffer[(x, y)].symbol() == "╭")
                .find(|&(x, y)| buffer[(x, y)].fg == color)
                .unwrap_or_else(|| panic!("no {mode:?} colored rounded corner\n{screen}"));
            assert_eq!(buffer[(x, y)].fg, color);
        }
    }

    #[test]
    fn a_saved_notice_is_a_green_snackbar_not_status_text() {
        let mut app = App::new(Buffer::from_text("# Product\n"), None);
        app.set_screen_size(80, 12);
        app.message = Some(r"Saved E:\Work\Duckx Canvas\PRODUCT.md".into());
        assert!(app.flush_notice());
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let screen = draw(&app, 80, 12);
        let lines: Vec<&str> = screen.lines().collect();
        assert!(
            !lines[11].contains("Saved"),
            "not in the status line: {screen}"
        );
        let row = lines
            .iter()
            .position(|line| line.contains(r"Saved E:\Work\Duckx Canvas\PRODUCT.md"))
            .unwrap_or_else(|| panic!("{screen}"));
        assert!(lines[row - 1].contains("╭ Done "), "{screen}");
        assert!(
            lines[row + 1].contains("╰") && lines[row + 1].contains("╯"),
            "{screen}"
        );
        assert_eq!(row + 2, 11, "sits right on the status bar");
        let x = lines[row - 1].chars().position(|c| c == '╭').unwrap() as u16;
        assert_eq!(buffer[(x, row as u16 - 1)].fg, app.styles().git_added);
    }

    #[test]
    fn an_error_notice_uses_the_error_color() {
        let mut app = App::new(Buffer::from_text(""), None);
        app.set_screen_size(80, 12);
        app.message = Some("Cannot save a.rs: Access is denied. (os error 5)".into());
        app.flush_notice();
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let screen = draw(&app, 80, 12);
        let lines: Vec<&str> = screen.lines().collect();
        let top = lines
            .iter()
            .position(|line| line.contains("╭ Error "))
            .unwrap_or_else(|| panic!("{screen}"));
        let x = lines[top].chars().position(|c| c == '╭').unwrap() as u16;
        assert_eq!(buffer[(x, top as u16)].fg, app.styles().diagnostic_error);
        assert!(lines[top + 1].contains("Cannot save a.rs"), "{screen}");
    }

    #[test]
    fn progress_stays_in_the_status_line() {
        let mut app = App::new(Buffer::from_text(""), None);
        app.message = Some("Saving PRODUCT.md…".into());
        assert!(!app.flush_notice());
        let screen = draw(&app, 80, 12);
        assert!(
            screen
                .lines()
                .nth(11)
                .unwrap()
                .contains("Saving PRODUCT.md…"),
            "{screen}"
        );
        assert!(!screen.contains("╭ "), "{screen}");
    }

    #[test]
    fn a_folded_reply_sits_above_the_status_bar_in_a_rounded_note() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.set_screen_size(80, 24);
        app.snackbar = Some(crate::app::Snackbar {
            text: "Sorted the list.".into(),
            kind: crate::app::NoticeKind::Info,
            title: " Assistant · F6 ",
            assistant: true,
            until: std::time::Instant::now() + std::time::Duration::from_secs(6),
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("Sorted the list."), "{screen}");
        assert!(screen.contains("F6"), "{screen}");
        let corner = (0..24u16)
            .flat_map(|y| (0..80u16).map(move |x| (x, y)))
            .find(|&(x, y)| {
                buffer[(x, y)].symbol() == "╭" && buffer[(x, y)].fg == app.styles().diagnostic_info
            })
            .expect("rounded note");
        assert!(corner.0 > 40, "the note sits on the right, at {corner:?}");
        assert!(
            corner.1 < 23,
            "the note sits above the status bar, at {corner:?}"
        );
        assert!(
            screen
                .lines()
                .last()
                .is_some_and(|row| !row.contains("Sorted"))
        );
    }

    #[test]
    fn assistant_messages_wrap_instead_of_stopping_at_the_edge() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.set_screen_size(80, 24);
        let body = format!("HEAD{}TAIL", " word".repeat(30));
        app.agent.transcript.push(crate::agent::TranscriptLine {
            user: false,
            text: body,
        });
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("HEAD"), "{screen}");
        assert!(screen.contains("TAIL"), "{screen}");
    }

    #[test]
    fn assistant_approval_shows_buttons_and_diff_card() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.agent.busy = true;
        app.agent.status = "approve apply_edit · ←/→ Enter".into();
        app.agent.pending = Some(crate::agent::PendingTool {
            turn: 1,
            call_id: "c1".into(),
            name: "apply_edit".into(),
            arguments: r#"{"path":"demo.txt","find":"hello","replace":"hi"}"#.into(),
            summary: "apply_edit · demo.txt\n- hello\n+ hi".into(),
            choice: crate::agent::ApprovalChoice::Yes,
        });
        app.set_screen_size(80, 24);
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("apply_edit"), "{screen}");
        assert!(screen.contains("- hello"), "{screen}");
        assert!(screen.contains("+ hi"), "{screen}");
        assert!(screen.contains("[ Yes ]"), "{screen}");
        assert!(screen.contains("[ No ]"), "{screen}");
        assert!(screen.contains("> [ Yes ]"), "{screen}");
        assert!(screen.contains("[ Yes, this session ]"), "{screen}");
        app.agent.pending.as_mut().unwrap().choice = crate::agent::ApprovalChoice::No;
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("> [ No ]"), "{screen}");
        app.agent.pending.as_mut().unwrap().choice = crate::agent::ApprovalChoice::Session;
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("> [ Yes, this session ]"), "{screen}");
    }

    #[test]
    fn assistant_title_lists_session_approved_tools() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.agent.status = "ready".into();
        app.agent.session_allow.insert("create_file".into());
        app.agent.session_allow.insert("apply_edit".into());
        app.set_screen_size(100, 24);
        let screen = draw(&app, 100, 24);
        assert!(
            screen.contains("ready · ✓ session-approved: create_file, apply_edit"),
            "{screen}"
        );
    }

    #[test]
    fn assistant_panel_hides_outside_agent_mode() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.handle(SemanticAction::OpenCommandBar);
        let screen = draw(&app, 80, 24);
        assert!(!screen.contains("Assistant"), "{screen}");
        assert!(screen.contains("fn main"), "{screen}");
        assert!(screen.contains("COMMAND"), "{screen}");
    }

    #[test]
    fn assistant_slash_popup_shows_command_hints() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.set_screen_size(80, 24);
        app.handle(SemanticAction::Agent(AgentAction::Insert("/".into())));
        assert!(
            matches!(
                app.agent.popup,
                Some(crate::agent::AgentPopup::Slash { .. })
            ),
            "popup state missing after typing /"
        );
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("/new"), "missing /new\n{screen}");
        assert!(screen.contains("/help"), "missing /help\n{screen}");
        assert!(
            screen.contains("Start a new chat") || screen.contains("new chat"),
            "missing command summary\n{screen}"
        );
        assert!(screen.contains("> /") || screen.contains("/"), "{screen}");
    }

    #[test]
    fn assistant_at_popup_lists_matching_files() {
        use crate::picker::IndexedFile;

        let mut app = App::new(Buffer::from_text("stay\n"), None);
        app.explorer = Explorer::new(PathBuf::from("/work/duckx-web"));
        app.agent.open = true;
        app.agent.focused = true;
        app.set_screen_size(80, 24);
        use std::sync::Arc;
        app.file_index = Some(crate::app::CachedFiles {
            root: PathBuf::from("/work/duckx-web"),
            files: Arc::new(vec![
                IndexedFile {
                    relative: "DESIGN.md".into(),
                    name_at: 0,
                },
                IndexedFile {
                    relative: "AGENTS.md".into(),
                    name_at: 0,
                },
                IndexedFile {
                    relative: "src/main.rs".into(),
                    name_at: 4,
                },
            ]),
            truncated: false,
        });
        app.handle(SemanticAction::Agent(AgentAction::Insert(
            "Create the web from @Desi".into(),
        )));
        assert!(
            matches!(
                &app.agent.popup,
                Some(crate::agent::AgentPopup::Mention { paths, .. }) if paths.iter().any(|p| p.contains("DESIGN"))
            ),
            "popup paths: {:?}",
            app.agent.popup
        );
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("DESIGN.md"), "missing DESIGN.md\n{screen}");
        assert!(
            screen.contains("@Desi") || screen.contains("Desi"),
            "prompt missing\n{screen}"
        );
    }

    #[test]
    fn assistant_slash_popup_visible_in_small_panel() {
        let mut app = App::new(Buffer::from_text("x\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.set_screen_size(60, 12);
        app.handle(SemanticAction::Agent(AgentAction::Insert("/".into())));
        let screen = draw(&app, 60, 12);
        assert!(
            screen.contains("/new") || screen.contains("/help"),
            "hints missing in small panel\n{screen}"
        );
    }

    #[test]
    fn assistant_spinner_turns_while_busy() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.agent.busy = true;
        app.agent.status = "waiting".into();
        app.agent.spin = 0;
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("⠋ waiting"), "{screen}");
        app.advance_agent_spin();
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("⠙ waiting"), "{screen}");
        app.agent.busy = false;
        app.agent.status = "ready".into();
        app.advance_agent_spin();
        assert_eq!(app.agent.spin, 1);
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("ready"), "{screen}");
        assert!(!screen.contains('⠋'), "{screen}");
    }

    #[test]
    fn the_wait_spinner_does_not_keep_the_cursor() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.agent.busy = true;
        app.agent.status = "waiting".into();
        app.agent.spin = 0;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        super::draw(&mut terminal, &app).unwrap();
        let (x, y) = cursor::position().expect("prompt cursor");
        let cursor_cell = &terminal.backend().buffer()[(x, y)];
        assert_ne!(cursor_cell.symbol(), "⠋");
        assert!(
            cursor_cell.modifier.contains(Modifier::REVERSED),
            "prompt cursor is a reversed cell"
        );
        let spinner = (0..24).find_map(|row| {
            (0..80).find_map(|col| {
                (terminal.backend().buffer()[(col, row)].symbol() == "⠋").then_some((col, row))
            })
        });
        assert_ne!(spinner, Some((x, y)));
    }

    /// Cells of the first editor row, from the first text column, after a full draw.
    fn text_row(app: &App) -> Vec<ratatui::buffer::Cell> {
        let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
        super::draw(&mut terminal, app).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let starts =
            |x: u16, y: u16| buffer[(x, y)].symbol() == "f" && buffer[(x + 1, y)].symbol() == "(";
        let (x, y) = (0..24)
            .find_map(|y| (0..59).find(|&x| starts(x, y)).map(|x| (x, y)))
            .expect("text row");
        (x..60).map(|x| buffer[(x, y)].clone()).collect()
    }

    #[test]
    fn the_bracket_pair_at_the_cursor_is_bold_on_the_match_background() {
        let mut app = App::new(Buffer::from_text("f(a[b]c)\n"), None);
        app.buffer_mut().move_to(1, false);
        let styles = *app.styles();
        let match_bg = styles.bracket_match.bg.unwrap();
        let row = text_row(&app);
        let (open, close) = (&row[1], &row[7]);
        assert_eq!((open.symbol(), close.symbol()), ("(", ")"));
        for cell in [open, close] {
            assert_eq!(cell.bg, match_bg);
            assert!(cell.modifier.contains(Modifier::BOLD));
        }
        assert!(
            open.modifier.contains(Modifier::REVERSED),
            "the block cursor still shows"
        );
        assert_eq!(
            row[3].bg, styles.editor_bg,
            "other brackets keep the canvas"
        );
        // The cursor right after `)` (end of line) matches the `)` before it.
        app.buffer_mut().move_to(8, false);
        let row = text_row(&app);
        assert_eq!(row[1].bg, match_bg);
        assert_eq!(row[7].bg, match_bg);
    }

    #[test]
    fn selection_draws_over_the_match_and_diagnostics_over_colors() {
        let mut app = App::new(Buffer::from_text("f(a)\n"), None);
        app.buffer_mut().move_to(0, false);
        app.buffer_mut().move_to(2, true);
        let styles = *app.styles();
        let row = text_row(&app);
        // The cursor (head) is at `a`, so the `(` before it is matched, but it is selected.
        assert_eq!(row[1].bg, styles.selection.bg.unwrap());
        assert_eq!(row[3].bg, styles.bracket_match.bg.unwrap());
    }

    #[test]
    fn brackets_are_colored_by_depth_and_unmatched_ones_stand_out() {
        let mut app = App::new(Buffer::from_text("f(a[b{c}d]e)) x\n"), None);
        app.buffer_mut().move_to(15, false);
        let syntax = app.appearance.syntax.clone();
        let row = text_row(&app);
        let fg = |i: usize| row[i].fg;
        assert_eq!(fg(1), syntax.bracket_color(0));
        assert_eq!(fg(3), syntax.bracket_color(1));
        assert_eq!(fg(5), syntax.bracket_color(2));
        assert_eq!(fg(7), syntax.bracket_color(2));
        assert_eq!(fg(9), syntax.bracket_color(1));
        assert_eq!(fg(11), syntax.bracket_color(0));
        assert_eq!(fg(12), syntax.bracket_error_color());
        assert_ne!(syntax.bracket_color(0), syntax.bracket_color(1));
        assert_eq!(
            syntax.bracket_color(3),
            syntax.bracket_color(0),
            "three colors cycle"
        );
    }

    #[test]
    fn both_bracket_settings_off_draw_the_old_look() {
        let mut app = App::new(Buffer::from_text("f(a[b]c)) x\n"), None);
        app.buffer_mut().move_to(1, false);
        app.editor_prefs.match_brackets = false;
        app.editor_prefs.colorize_brackets = false;
        let styles = *app.styles();
        let text = app.appearance.syntax.color(crate::theme::SyntaxRole::Text);
        let row = text_row(&app);
        for i in [1, 3, 5, 7, 8] {
            assert_eq!(row[i].fg, text, "column {i}");
            assert!(!row[i].modifier.contains(Modifier::BOLD), "column {i}");
        }
        assert_eq!(row[7].bg, styles.editor_bg);
    }

    #[test]
    fn an_unfocused_editor_shows_no_bracket_match() {
        let mut app = App::new(Buffer::from_text("f(a)\n"), None);
        app.buffer_mut().move_to(1, false);
        app.handle(crate::action::SemanticAction::OpenCommandBar);
        let row = text_row(&app);
        assert_eq!(row[3].bg, app.styles().editor_bg);
    }

    #[test]
    fn bracket_colors_line_up_after_thai_wide_text_and_tabs() {
        let mut app = App::new(Buffer::from_text("f\tก界(x)\n"), None);
        app.buffer_mut().move_to(0, false);
        let syntax = app.appearance.syntax.clone();
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        super::draw(&mut terminal, &app).unwrap();
        let buffer = terminal.backend().buffer();
        let y = (0..8)
            .find(|&y| (0..60).any(|x| buffer[(x, y)].symbol() == "f"))
            .unwrap();
        let open = (0..60).find(|&x| buffer[(x, y)].symbol() == "(").unwrap();
        let close = (0..60).find(|&x| buffer[(x, y)].symbol() == ")").unwrap();
        assert_eq!(close, open + 2);
        assert_eq!(buffer[(open, y)].fg, syntax.bracket_color(0));
        assert_eq!(buffer[(close, y)].fg, syntax.bracket_color(0));
        assert_eq!(buffer[(open + 1, y)].symbol(), "x");
    }

    #[test]
    fn the_editor_cursor_is_a_reversed_cell() {
        let app = App::new(Buffer::from_text("fn main() {}\n"), None);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        super::draw(&mut terminal, &app).unwrap();
        let (x, y) = cursor::position().expect("editor cursor");
        let cell = &terminal.backend().buffer()[(x, y)];
        assert_eq!(cell.symbol(), "f");
        assert!(cell.modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn settings_model_draft_places_the_cursor_after_the_text() {
        use crate::settings::{Page, SettingId, TextDraft, sections};

        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        let section = sections()
            .iter()
            .position(|item| item.name == "AI")
            .unwrap();
        let row = sections()[section]
            .items
            .iter()
            .position(|item| item.id == SettingId::AiModel)
            .unwrap();
        let mut page = Page::new();
        page.section = section;
        page.row = row;
        page.inside = true;
        page.text = Some(TextDraft::new("qwen".into()));
        app.settings = Some(page);
        let (x, y) = cursor_at(&app, 80, 24);
        let line = draw(&app, 80, 24);
        let line = line.lines().nth(y as usize).unwrap();
        let name_at = line.find("qwen").expect(line);
        let columns: Vec<char> = line.chars().collect();
        let end = line[..name_at].chars().count() + "qwen".chars().count();
        assert!(end < columns.len(), "{line}");
        assert_eq!(columns[end], ' ', "{line}");
        assert_eq!(x as usize, end, "{line}");
    }

    fn ai_settings_app(id: crate::settings::SettingId) -> App {
        use crate::settings::{Page, sections};
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        let section = sections()
            .iter()
            .position(|item| item.name == "AI")
            .unwrap();
        let row = sections()[section]
            .items
            .iter()
            .position(|item| item.id == id)
            .unwrap();
        let mut page = Page::new();
        page.section = section;
        page.row = row;
        page.inside = true;
        app.settings = Some(page);
        app
    }

    #[test]
    fn an_api_key_draft_is_drawn_as_dots() {
        use crate::settings::{SettingId, TextDraft};
        let mut app = ai_settings_app(SettingId::AiApiKey);
        app.settings.as_mut().unwrap().text = Some(TextDraft::new("sk-secret".into()));
        let screen = draw(&app, 100, 40);
        assert!(!screen.contains("sk-secret"), "{screen}");
        assert!(screen.contains("•••••••••"), "{screen}");
        let (x, y) = cursor_at(&app, 100, 40);
        let line: Vec<char> = screen.lines().nth(y as usize).unwrap().chars().collect();
        assert_eq!(line[x as usize - 1], '•', "cursor sits after the last dot");
        assert_eq!(line[x as usize], ' ');
    }

    #[test]
    fn a_named_provider_shows_in_the_rows_and_the_provider_list() {
        use crate::settings::SettingId;
        let mut app = ai_settings_app(SettingId::AiProvider);
        let screen = draw(&app, 110, 44);
        assert!(
            !screen.contains("│ Provider name"),
            "hidden for a built-in: {screen}"
        );
        assert!(!screen.contains("│ Delete provider"), "{screen}");
        assert!(screen.contains("│ Add provider"), "{screen}");
        app.ai.add_named("Lab").unwrap();
        app.ai.named[0].models = vec!["qwen3:32b".into()];
        let screen = draw(&app, 110, 44);
        assert!(screen.contains("Lab · Ollama ▾"), "{screen}");
        assert!(screen.contains("enter twice removes Lab"), "{screen}");
        assert!(screen.contains("qwen3:32b"), "{screen}");
        app.handle(crate::action::SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        let screen = draw(&app, 110, 44);
        assert!(screen.contains("OpenRouter"), "{screen}");
        assert!(screen.contains("› Lab · Ollama"), "{screen}");
    }

    #[test]
    fn model_tools_and_detected_limits_read_for_the_current_model() {
        use crate::settings::SettingId;
        let mut app = ai_settings_app(SettingId::AiModelTools);
        let screen = draw(&app, 110, 40);
        assert!(
            !screen.contains("│ Model tools"),
            "hidden until a model is set: {screen}"
        );
        assert!(!screen.contains("│ Detected limits"), "{screen}");
        app.ai.model = "gemma3".into();
        app.ai.set_choice(SettingId::AiModelTools, 2);
        let key = crate::agent::capability_key_for(&app.ai.endpoint(), "gemma3", true);
        app.ai.detected.learn(&key, true, true);
        let screen = draw(&app, 110, 40);
        let row = |name: &str| {
            screen
                .lines()
                .find(|line| line.contains(name))
                .unwrap()
                .to_string()
        };
        assert!(row("Model tools").contains("Off ▾"), "{screen}");
        assert!(
            row("Detected limits").contains("no tools, no think · enter forgets"),
            "{screen}"
        );
    }

    #[test]
    fn model_limit_rows_show_the_value_they_fall_back_to() {
        use crate::settings::{ModelLimits, SettingId};
        let mut app = ai_settings_app(SettingId::AiModelContext);
        let screen = draw(&app, 110, 40);
        assert!(!screen.contains("│ Model context"), "{screen}");
        assert!(!screen.contains("│ Model max output"), "{screen}");
        app.ai.model = "qwen3:8b".into();
        let screen = draw(&app, 110, 40);
        assert!(screen.contains("16384 (Context size)"), "{screen}");
        assert!(screen.contains("16384 (Max tokens)"), "{screen}");
        app.ai.set_model_limits(ModelLimits {
            context: Some(40_960),
            max_output: None,
        });
        let screen = draw(&app, 110, 40);
        let row = screen
            .lines()
            .find(|line| line.contains("Model context"))
            .unwrap();
        assert!(
            row.contains("40960") && !row.contains("(Context size)"),
            "{row}"
        );
        app.ai
            .switch_provider(crate::settings::AiProvider::OpenRouter);
        app.ai.model = "anthropic/claude-sonnet-4".into();
        let screen = draw(&app, 110, 40);
        assert!(screen.contains("(omit · Max tokens)"), "{screen}");
    }

    #[test]
    fn rows_for_another_provider_are_hidden_not_greyed() {
        use crate::settings::{AiProvider, SettingId};
        let mut app = ai_settings_app(SettingId::AiProvider);
        let screen = draw(&app, 110, 40);
        assert!(screen.contains("│ Thinking"), "Ollama: {screen}");
        assert!(!screen.contains("OpenRouter app name"), "{screen}");
        for tag in [
            "· Ollama only",
            "· OpenRouter only",
            "· named only",
            "set a model first",
        ] {
            assert!(!screen.contains(tag), "nothing is greyed: {screen}");
        }
        app.ai.switch_provider(AiProvider::OpenRouter);
        let screen = draw(&app, 110, 40);
        assert!(!screen.contains("│ Thinking"), "{screen}");
        assert!(screen.contains("│ OpenRouter app name"), "{screen}");
        assert!(screen.contains("│ OpenRouter referer"), "{screen}");
        assert!(
            screen.contains("│ Context size"),
            "every provider: {screen}"
        );
        assert!(!screen.contains("· Ollama only"), "{screen}");
        assert!(screen.contains("OpenRouter ▾"), "{screen}");
        assert!(
            screen.contains("https://openrouter.ai/api/v1 (default)"),
            "{screen}"
        );
        assert!(
            screen.contains("(not set · or set OPENROUTER_API_KEY)"),
            "{screen}"
        );
        assert!(screen.contains("(omit)"), "{screen}");
    }

    #[test]
    fn a_long_server_draft_scrolls_to_keep_the_cursor_on_screen() {
        use crate::command::LineMove;
        use crate::settings::{SettingId, TextDraft};
        let mut app = ai_settings_app(SettingId::AiServer);
        let long = format!("https://{}.example.com/v1", "very-long-host-name".repeat(6));
        app.settings.as_mut().unwrap().text = Some(TextDraft::new(long.clone()));
        let screen = draw(&app, 80, 30);
        let server_line = |screen: &str| {
            screen
                .lines()
                .find(|line| line.contains("│ Server"))
                .unwrap()
                .to_string()
        };
        let line = server_line(&screen);
        assert!(line.contains(".example.com/v1"), "{line}");
        assert!(!line.contains("https://"), "the start scrolls off: {line}");
        let draft = app.settings.as_mut().unwrap().text.as_mut().unwrap();
        draft.input.move_cursor(LineMove::Home);
        let screen = draw(&app, 80, 30);
        assert!(screen.contains("https://very"), "{screen}");
        let (x, y) = cursor_at(&app, 80, 30);
        let line: Vec<char> = screen.lines().nth(y as usize).unwrap().chars().collect();
        assert_eq!(line[x as usize], 'h', "{}", line.iter().collect::<String>());
        assert!(x < 80);
    }

    /// Cells of the screen, for checking colors.
    fn cells(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn row_text(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    /// The highlighted entry of a framed list is a bar across the whole inside
    /// of the frame, in a color the rows behind the list do not use.
    fn assert_full_bar(buffer: &ratatui::buffer::Buffer, app: &App, marker_row: u16) {
        let bar = app.styles().selection.bg.unwrap();
        let line = row_text(buffer, marker_row);
        let chars: Vec<&str> = (0..buffer.area.width)
            .map(|x| buffer[(x, marker_row)].symbol())
            .collect();
        let marker = (1..chars.len())
            .find(|x| chars[*x] == "›" && chars[*x - 1] == "│")
            .expect("marker") as u16;
        let left = marker - 1;
        assert_eq!(buffer[(left, marker_row)].symbol(), "│", "{line}");
        let right = (left + 1..buffer.area.width)
            .find(|x| buffer[(*x, marker_row)].symbol() == "│")
            .expect("right border");
        for x in left + 1..right {
            assert_eq!(buffer[(x, marker_row)].bg, bar, "column {x}: {line}");
        }
        assert_ne!(bar, app.styles().sidebar_bg);
    }

    #[test]
    fn the_provider_picker_is_a_framed_list_with_a_full_width_bar() {
        use crate::settings::SettingId;
        let mut app = ai_settings_app(SettingId::AiProvider);
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Down,
        ));
        let buffer = cells(&app, 100, 40);
        let screen = draw(&app, 100, 40);
        let lines: Vec<&str> = screen.lines().collect();
        let row = lines
            .iter()
            .position(|line| line.contains("│ Provider"))
            .unwrap();
        assert!(lines[row + 1].contains("╭ Provider"), "{screen}");
        assert!(lines[row + 2].contains("Ollama"), "{screen}");
        assert!(lines[row + 3].contains("› LM Studio"), "{screen}");
        assert!(lines[row + 6].contains("╰"), "{screen}");
        assert!(
            lines[row + 6].contains("↑↓ move  enter select  esc"),
            "{screen}"
        );
        assert_full_bar(&buffer, &app, row as u16 + 3);
    }

    #[test]
    fn the_command_list_and_assistant_lists_are_framed_with_a_bar() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "s".into(),
        )));
        let buffer = cells(&app, 80, 20);
        let marker = (0..20)
            .find(|y| row_text(&buffer, *y).contains("› "))
            .expect("highlight");
        assert!(row_text(&buffer, marker - 1).contains("╭ Commands"));
        assert_full_bar(&buffer, &app, marker);

        let mut app = App::new(Buffer::from_text("x\n"), None);
        app.agent.open = true;
        app.agent.focused = true;
        app.set_screen_size(80, 24);
        app.handle(SemanticAction::Agent(AgentAction::Insert("/".into())));
        let buffer = cells(&app, 80, 24);
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("╭ Commands"), "{screen}");
        assert!(screen.contains("↑↓ tab enter esc ╯"), "{screen}");
        let marker = (0..24)
            .find(|y| row_text(&buffer, *y).contains("› /new"))
            .expect("highlight");
        assert_full_bar(&buffer, &app, marker);
    }

    #[test]
    fn open_lists_never_panic_on_tiny_screens() {
        use crate::settings::{SettingId, TextDraft};
        let mut picker = ai_settings_app(SettingId::AiProvider);
        picker.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        let mut recent = ai_settings_app(SettingId::AiModel);
        for model in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
            recent.ai.model = model.into();
            recent.ai.remember_current();
        }
        let mut draft = TextDraft::new(String::new());
        draft.pick = Some(9);
        recent.settings.as_mut().unwrap().text = Some(draft);
        let mut bar = App::new(Buffer::from_text("x\n"), None);
        bar.handle(SemanticAction::OpenCommandBar);
        let mut slash = App::new(Buffer::from_text("x\n"), None);
        slash.agent.open = true;
        slash.agent.focused = true;
        slash.handle(SemanticAction::Agent(AgentAction::Insert("/".into())));
        for app in [&picker, &recent, &bar, &slash] {
            for width in [1u16, 4, 8, 12, 20, 33, 47] {
                for height in [1u16, 2, 3, 4, 5, 7, 9, 12] {
                    draw(app, width, height);
                }
            }
        }
        // Ten recent models in a short page scroll and keep the highlight.
        let screen = draw(&recent, 90, 14);
        assert!(screen.contains("› a"), "{screen}");
        assert!(screen.contains("10/10"), "{screen}");
    }

    #[test]
    fn an_empty_recent_list_still_opens_with_a_hint() {
        use crate::settings::{AiProvider, SettingId};
        let mut app = ai_settings_app(SettingId::AiModel);
        app.ai.switch_provider(AiProvider::OpenaiCompatible);
        let screen = draw(&app, 100, 40);
        assert!(screen.contains("enter edit · recent list"), "{screen}");
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        let screen = draw(&app, 100, 40);
        let lines: Vec<&str> = screen.lines().collect();
        let row = lines
            .iter()
            .position(|line| line.contains("│ Model"))
            .unwrap();
        assert!(lines[row + 1].contains("╭ Recent"), "{screen}");
        assert!(
            lines[row + 2].contains("no recent values yet · saved when you press enter"),
            "{screen}"
        );
        assert!(lines[row + 3].contains("loading models from"), "{screen}");
        assert!(lines[row + 4].contains("╰"), "{screen}");
        assert!(screen.contains("↑↓ recent    del forget"), "{screen}");
        // A filter with no hit says so.
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Insert("zzz".into()),
        ));
        assert!(draw(&app, 100, 40).contains("no match · enter saves what you typed"));
    }

    #[test]
    fn the_server_row_offers_its_default_and_counts_recent_values() {
        use crate::settings::{AiProvider, SettingId};
        let mut app = ai_settings_app(SettingId::AiServer);
        app.ai.switch_provider(AiProvider::LmStudio);
        app.ai.server = "http://10.0.0.9:1234/v1".into();
        app.ai.remember_current();
        app.ai.server = "http://10.0.0.8:1234/v1".into();
        app.ai.remember_current();
        assert!(draw(&app, 100, 40).contains("enter edit · 2 recent"));
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        let screen = draw(&app, 100, 40);
        assert!(screen.contains("http://10.0.0.8:1234/v1"), "{screen}");
        assert!(screen.contains("http://10.0.0.9:1234/v1"), "{screen}");
        let default = screen
            .lines()
            .find(|line| line.contains("http://127.0.0.1:1234/v1"))
            .expect("default offered");
        assert!(default.contains("default │"), "{default}");
    }

    #[test]
    fn the_recent_list_opens_under_the_model_row_with_its_sources() {
        use crate::settings::{SettingId, TextDraft};
        let mut app = ai_settings_app(SettingId::AiModel);
        for model in ["llama3.2", "qwen3:8b"] {
            app.ai.model = model.into();
            app.ai.remember_current();
        }
        app.listed_models = Some((
            "http://127.0.0.1:11434/api/tags".into(),
            vec!["gemma3".into()],
        ));
        let mut draft = TextDraft::new("qwen3:8b".into());
        draft.pick = Some(0);
        app.settings.as_mut().unwrap().text = Some(draft);
        let screen = draw(&app, 100, 40);
        let lines: Vec<&str> = screen.lines().collect();
        let row = lines
            .iter()
            .position(|line| line.contains("│ Model"))
            .unwrap();
        assert!(
            lines[row + 1].contains("╭ Recent"),
            "the list is framed right under the row\n{screen}"
        );
        assert!(
            lines[row + 2].contains("› qwen3:8b") && lines[row + 2].contains("recent │"),
            "{screen}"
        );
        assert!(
            lines[row + 3].contains("llama3.2") && lines[row + 3].contains("recent │"),
            "{screen}"
        );
        assert!(
            lines[row + 4].contains("gemma3") && lines[row + 4].contains("server │"),
            "{screen}"
        );
        assert!(lines[row + 5].contains("╰"), "{screen}");
        assert!(lines[row + 5].contains("↑↓ pick  del forget"), "{screen}");
        assert!(screen.contains("↑↓ recent    del forget"), "{screen}");
    }

    #[test]
    fn clear_recent_history_says_how_many_values_it_keeps() {
        use crate::settings::SettingId;
        let mut app = ai_settings_app(SettingId::AiClearRecent);
        assert!(draw(&app, 100, 40).contains("(empty)"));
        app.ai.model = "qwen3:8b".into();
        app.ai.remember_current();
        assert!(draw(&app, 100, 40).contains("1 saved · enter clears"));
    }

    #[test]
    fn command_bar_overlay_shows_input_and_suggestions() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "go".into(),
        )));
        let screen = draw(&app, 80, 20);
        let lines: Vec<&str> = screen.lines().collect();
        let hint = lines
            .iter()
            .copied()
            .find(|line| line.contains("goto <line>"))
            .expect("goto row");
        let status = *lines.last().unwrap();
        assert!(status.contains(" COMMAND "), "{status}");
        assert!(status.contains("❯"), "{status}");
        assert!(status.contains("go"), "{status}");
        assert!(!status.contains("goto"), "{status}");
        assert!(!status.contains("[No Name]"), "{status}");
        assert!(!status.contains("NORMAL"), "{status}");
        assert!(screen.contains("goto <line>"), "{screen}");
        assert!(screen.contains("Go to line number"), "{screen}");
        assert!(hint.contains("› goto <line>"), "{hint}");
        let keys = lines[lines.len() - 2];
        assert!(keys.starts_with(" ╰"), "floats one column in: {keys}");
        assert!(keys.contains("↑↓"), "{keys}");
        assert!(keys.contains("tab"), "{keys}");
        assert!(keys.contains("esc"), "{keys}");
        assert!(screen.contains("╭ Commands"), "{screen}");
    }

    #[test]
    fn file_picker_is_a_rounded_modal_of_matching_files() {
        use crate::jobs::{AppEvent, Job};
        use crate::picker::IndexedFile;

        let mut app = App::new(Buffer::from_text("stay\n"), None);
        app.explorer = Explorer::new(PathBuf::from("/work/duckx"));
        app.handle(SemanticAction::OpenFilePicker);
        let _ = app.take_jobs();
        app.handle_event(AppEvent::FilesIndexed {
            root: PathBuf::from("/work/duckx"),
            generation: 1,
            files: vec![
                IndexedFile {
                    relative: "src/app.rs".into(),
                    name_at: 4,
                },
                IndexedFile {
                    relative: "src/app/widget.rs".into(),
                    name_at: 8,
                },
            ],
            truncated: false,
        });
        let jobs = app.take_jobs();
        for job in jobs {
            app.handle_event(crate::jobs::run(job));
        }
        app.handle(SemanticAction::Picker(crate::action::PickerAction::Insert(
            "app".into(),
        )));
        let jobs = app.take_jobs();
        assert!(
            jobs.iter()
                .any(|job| matches!(job, Job::FilterFiles { .. }))
        );
        for job in jobs {
            app.handle_event(crate::jobs::run(job));
        }
        let screen = draw(&app, 80, 24);
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(screen.contains(corner), "missing rounded corner {corner}");
        }
        for square in ["┌", "┐", "└", "┘"] {
            assert!(!screen.contains(square), "found square corner {square}");
        }
        assert!(screen.contains("src/app.rs"), "{screen}");
        assert!(screen.contains("❯"), "{screen}");
        assert!(screen.contains("OPEN"), "{screen}");
        assert_eq!(app.buffer().rope().to_string(), "stay\n");
    }

    #[test]
    fn file_picker_cursor_follows_left_and_right() {
        let mut app = App::new(Buffer::from_text("stay\n"), None);
        app.handle(SemanticAction::OpenFilePicker);
        let picker = app.file_picker.as_mut().unwrap();
        picker.query = "hello".into();
        picker.cursor = picker.query.len();
        let end = cursor_at(&app, 80, 24);
        app.handle(SemanticAction::Picker(
            crate::action::PickerAction::CursorLeft,
        ));
        let on_o = cursor_at(&app, 80, 24);
        assert_eq!(on_o.1, end.1);
        assert_eq!(on_o.0 + 1, end.0, "left should move the block onto o");
        let symbol = cell_at(&app, 80, 24, on_o.0, on_o.1);
        assert_eq!(symbol, "o");
        app.handle(SemanticAction::Picker(
            crate::action::PickerAction::CursorLeft,
        ));
        let on_l = cursor_at(&app, 80, 24);
        assert_eq!(on_l.0 + 1, on_o.0);
        app.handle(SemanticAction::Picker(
            crate::action::PickerAction::CursorRight,
        ));
        assert_eq!(cursor_at(&app, 80, 24), on_o);
    }

    #[test]
    fn command_bar_cursor_is_drawn_where_it_edits_and_the_input_scrolls() {
        use crate::command::LineMove;
        let mut app = App::new(Buffer::from_text(""), None);
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "rename index.html".into(),
        )));
        let at_end = cursor_at(&app, 80, 20);
        for _ in 0..5 {
            app.handle(SemanticAction::CommandBar(CommandBarAction::Cursor(
                LineMove::Left,
            )));
        }
        let before_dot = cursor_at(&app, 80, 20);
        assert_eq!(before_dot, (at_end.0 - 5, at_end.1));
        assert_eq!(cell_at(&app, 80, 20, before_dot.0, before_dot.1), ".");

        // Wide (Thai and CJK) text is measured by display width.
        app.command_bar.as_mut().unwrap().set_input("new-file 日本");
        let wide_end = cursor_at(&app, 80, 20);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Cursor(
            LineMove::Left,
        )));
        assert_eq!(cursor_at(&app, 80, 20).0 + 2, wide_end.0);

        // Longer than the bar: the input scrolls so the cursor stays on screen.
        let long = format!("new-file {}end.rs", "folder/".repeat(20));
        app.command_bar.as_mut().unwrap().set_input(long);
        let width = 40;
        let (x, _) = cursor_at(&app, width, 20);
        assert!(x < width, "cursor on screen: {x}");
        let status = draw(&app, width, 20);
        let status = status.lines().last().unwrap().to_string();
        assert!(status.contains("end.rs"), "{status}");
        app.handle(SemanticAction::CommandBar(CommandBarAction::Cursor(
            LineMove::Home,
        )));
        let status = draw(&app, width, 20);
        let status = status.lines().last().unwrap().to_string();
        assert!(status.contains("new-file"), "{status}");
        assert!(!status.contains("end.rs"), "{status}");
        let (home_x, _) = cursor_at(&app, width, 20);
        assert_eq!(
            cell_at(&app, width, 20, home_x, 19),
            "n",
            "the cursor sits on the first character"
        );
    }

    fn cursor_at(app: &App, width: u16, height: u16) -> (u16, u16) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        cursor::position().expect("cursor")
    }

    fn cell_at(app: &App, width: u16, height: u16, x: u16, y: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        terminal.backend().buffer()[(x, y)].symbol().to_string()
    }

    #[test]
    fn command_bar_draws_a_folder_ghost_and_points_at_right() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.explorer = Explorer::new(PathBuf::from("/work/duckx-code"));
        app.explorer.open = true;
        app.explorer.focused = true;
        let dir = |path: &str| {
            let path = PathBuf::from(path);
            FileEntry {
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                depth: path.components().count(),
                path,
                is_dir: true,
            }
        };
        app.explorer
            .set_entries(vec![dir("examples"), dir("extra")]);
        app.explorer.enter_select();
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "move ex".into(),
        )));
        let screen = draw(&app, 100, 16);
        let status = screen.lines().last().unwrap();
        assert!(status.contains("extra"), "{status}");
        assert!(screen.contains('→'), "{screen}");
        assert_eq!(app.command_bar.as_ref().unwrap().input, "move ex");
    }

    #[test]
    fn command_hints_stack_downward_above_the_status_line() {
        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::OpenCommandBar);
        let screen = draw(&app, 100, 16);
        let lines: Vec<&str> = screen.lines().collect();
        let first = lines
            .iter()
            .position(|line| line.contains("file-picker"))
            .expect(&screen);
        assert!(
            lines[first].contains("Open a workspace file by name"),
            "{screen}"
        );
        assert!(lines[first + 1].contains("workspace"), "{screen}");
        assert!(lines[first + 1].contains("Open another folder"), "{screen}");
        assert!(lines[first + 2].contains("find"), "{screen}");
        assert!(
            lines[first + 2].contains("Find text in the file or explorer"),
            "{screen}"
        );
        assert!(lines[first + 3].contains("replace"), "{screen}");
        assert!(lines[first + 4].contains("goto <line>"), "{screen}");
        assert!(first + 4 < lines.len() - 1, "{screen}");
        assert!(!lines.last().unwrap().contains("[No Name]"));
    }

    #[test]
    fn hint_lists_matching_commands_in_order_above_the_input() {
        let mut app = App::new(Buffer::new(), None);
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "spli".into(),
        )));
        let screen = draw(&app, 80, 12);
        let lines: Vec<&str> = screen.lines().collect();
        let status = lines.len() - 1;
        assert!(lines[status - 4].contains("╭ Commands"), "{screen}");
        let right = lines[status - 3];
        let down = lines[status - 2];
        assert!(lines[status - 1].contains("╰"), "{screen}");
        assert!(right.contains("split-right"), "{right}");
        assert!(
            right.contains("Open an empty editor to the right"),
            "{right}"
        );
        assert!(down.contains("split-down"), "{down}");
        assert!(down.contains("below"), "{down}");
        assert!(lines[status].contains("spli"), "{screen}");
    }

    #[test]
    fn status_line_matches_lualine_layout() {
        let lines: Vec<String> = (0..100).map(|i| format!("line {i}")).collect();
        let mut app = App::new(
            Buffer::from_text(&lines.join("\n")),
            Some("docs/DESIGN.md".into()),
        );
        app.branch = Some("master".into());
        app.buffer_mut().goto_line(7);

        let screen = draw(&app, 100, 10);
        let status = screen.lines().last().unwrap();
        let lines: Vec<&str> = screen.lines().collect();
        let title = lines[0];
        for expected in [" NORMAL ", "\u{e0a0} master", " 8%   8:1 "] {
            assert!(
                status.contains(expected),
                "missing {expected:?} in {status:?}"
            );
        }
        assert!(title.contains("DESIGN.md"), "{title}");
        assert!(!status.contains("DESIGN.md"), "{status}");
        assert!(!status.contains("\u{e73e}"), "{status}");
        assert!(!status.contains("DUCKX"), "{status}");
        assert!(!status.contains("COMMAND"), "{status}");
        assert!(!status.contains("4 LF"), "{status}");
        assert!(status.find("NORMAL") < status.find("8%"));
        assert!(status.find("8%") < status.find("master"));
        assert!(!status.contains("[+]"));
        assert!(!title.contains("[+]"));
    }

    /// The assistant panel open with `used` tokens reported; the screen as rows.
    fn agent_with_context(width: u16, used: u32, limit: &str) -> (App, Vec<String>) {
        let mut app = App::new(Buffer::new(), None);
        app.ai.context_size = limit.into();
        app.agent.open = true;
        app.agent.focused = true;
        app.agent.context_used = Some((used, true));
        let screen = draw(&app, width, 16);
        (app, screen.lines().map(str::to_string).collect())
    }

    /// The floating panel's bottom border, `╰` to `╯`: the last row that has one.
    fn agent_bottom(rows: &[String]) -> (usize, String) {
        rows.iter()
            .enumerate()
            .rev()
            .find_map(|(y, row)| {
                let start = row.find('╰')?;
                let end = row.rfind('╯')? + '╯'.len_utf8();
                Some((y, row[start..end].to_string()))
            })
            .expect("assistant panel bottom border")
    }

    #[test]
    fn the_agent_panel_shows_context_use_in_its_bottom_right_corner() {
        let (_, rows) = agent_with_context(110, 12_400, "32768");
        let (_, bottom) = agent_bottom(&rows);
        assert!(bottom.ends_with("─ ctx 12.4k/32k 37% ─╯"), "{bottom:?}");
        let status = rows.last().unwrap();
        assert!(
            !status.contains("ctx"),
            "the status line is as before: {status:?}"
        );
        assert!(status.contains("AGENT"), "{status:?}");
    }

    #[test]
    fn context_use_turns_warning_then_error_colored() {
        let color = |used: u32| {
            let (app, rows) = agent_with_context(110, used, "10000");
            let (y, _) = agent_bottom(&rows);
            let row = &rows[y];
            let x = row[..row.find("ctx").unwrap()].chars().count() as u16;
            let mut terminal = Terminal::new(TestBackend::new(110, 16)).unwrap();
            terminal.draw(|frame| render(frame, &app)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (buffer[(x, y as u16)].fg, *app.styles())
        };
        let (fg, theme) = color(5_000);
        assert_eq!(Some(fg), theme.sidebar_dim.fg);
        let (fg, theme) = color(7_500);
        assert_eq!(fg, theme.diagnostic_warning);
        let (fg, theme) = color(9_500);
        assert_eq!(fg, theme.diagnostic_error);
    }

    #[test]
    fn a_narrow_agent_panel_shortens_then_hides_context_use() {
        let (_, rows) = agent_with_context(20, 900, "auto");
        assert!(
            agent_bottom(&rows).1.contains("─ ctx 900/16k 5% ─╯"),
            "{rows:?}"
        );
        let (_, rows) = agent_with_context(16, 900, "auto");
        let bottom = agent_bottom(&rows).1;
        assert!(
            bottom.contains("─ 900/16k ─╯") && !bottom.contains("ctx"),
            "{bottom:?}"
        );
        let (_, rows) = agent_with_context(10, 900, "auto");
        let bottom = agent_bottom(&rows).1;
        assert!(!bottom.contains("900"), "{bottom:?}");
        assert!(
            bottom.starts_with('╰') && bottom.ends_with('╯'),
            "{bottom:?}"
        );
    }

    #[test]
    fn the_slash_and_mention_lists_leave_the_context_corner_alone() {
        for typed in ["/", "@"] {
            let mut app = App::new(Buffer::new(), None);
            app.ai.context_size = "32768".into();
            app.agent.open = true;
            app.agent.focused = true;
            app.agent.context_used = Some((12_400, true));
            app.handle(SemanticAction::Agent(crate::action::AgentAction::Insert(
                typed.into(),
            )));
            assert!(app.agent.popup.is_some(), "{typed} opens its list");
            let screen = draw(&app, 110, 24);
            let rows: Vec<String> = screen.lines().map(str::to_string).collect();
            let (y, bottom) = agent_bottom(&rows);
            assert!(
                bottom.ends_with("─ ctx 12.4k/32k 37% ─╯"),
                "{typed}: {bottom:?}"
            );
            let list_bottom = rows
                .iter()
                .rposition(|row| row.contains("↑↓ tab enter esc"))
                .expect("list keys row");
            assert!(list_bottom < y, "{typed}: the list stays above the prompt");
        }
    }

    #[test]
    fn token_counts_read_short() {
        use super::agent::{context_text, short_tokens};
        assert_eq!(short_tokens(950), "950");
        assert_eq!(short_tokens(12_400), "12.4k");
        assert_eq!(short_tokens(32_768), "32k");
        assert_eq!(short_tokens(131_072), "128k");
        assert_eq!(short_tokens(150_400), "150k");
        assert_eq!(short_tokens(2_000), "2k");
        assert_eq!(
            context_text(1_200, None, 40).as_deref(),
            Some(" ctx 1.2k/? ")
        );
        assert_eq!(context_text(1_200, None, 9).as_deref(), Some(" 1.2k/? "));
        assert_eq!(context_text(1_200, None, 3), None);
    }

    #[test]
    fn status_line_without_repo_or_file() {
        let app = App::new(Buffer::new(), None);
        let screen = draw(&app, 60, 3);
        let lines: Vec<&str> = screen.lines().collect();
        let status = lines.last().unwrap();
        assert!(lines[0].contains("[No Name]"), "{screen}");
        assert!(!status.contains("[No Name]"), "{status}");
        assert!(status.contains("Top   1:1"), "{status}");
        assert!(!status.contains("\u{e0a0}"));
        assert!(!status.contains("\u{f017}"));
    }

    #[test]
    fn focus_keeps_only_the_active_buffer_until_the_command_bar_opens() {
        let mut app = App::new(Buffer::from_text("alpha"), Some("left.rs".into()));
        app.handle(SemanticAction::ToggleSidebar);
        app.handle(SemanticAction::Sidebar(SidebarAction::Escape));
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "split-right".into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
        for ch in "RIGHTTEXT".chars() {
            app.handle(SemanticAction::InsertChar(ch));
        }
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "focus".into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));

        let screen = draw(&app, 80, 12);
        let lines: Vec<&str> = screen.lines().collect();
        assert!(lines[0].contains("RIGHTTEXT"), "{screen}");
        assert!(!screen.contains("alpha"), "{screen}");
        assert!(!screen.contains("left.rs"), "{screen}");
        assert!(!screen.contains("[No Name]"), "{screen}");
        assert!(!screen.contains("NORMAL"), "{screen}");
        assert!(!screen.contains('╭'), "{screen}");

        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "go".into(),
        )));
        let open = draw(&app, 80, 12);
        let open_lines: Vec<&str> = open.lines().collect();
        assert!(open_lines[0].contains("RIGHTTEXT"), "{open}");
        assert!(open_lines.last().unwrap().contains("COMMAND"), "{open}");
        assert!(open.contains("Go to line number"), "{open}");
        assert!(!open.contains("NORMAL"), "{open}");
        assert!(!open.contains("left.rs"), "{open}");

        app.handle(SemanticAction::CommandBar(CommandBarAction::Close));
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "focus".into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
        let restored = draw(&app, 80, 12);
        let restored_lines: Vec<&str> = restored.lines().collect();
        assert!(restored_lines[0].contains("left.rs"), "{restored}");
        assert!(restored.contains("alpha"), "{restored}");
        assert!(restored.contains("RIGHTTEXT"), "{restored}");
        assert!(
            restored_lines.last().unwrap().contains("NORMAL"),
            "{restored}"
        );
        assert!(restored.contains('╭'), "{restored}");
    }

    #[test]
    fn dirty_file_shows_modified_marker_on_the_title() {
        let mut app = App::new(Buffer::from_text("hi"), Some("src/main.rs".into()));
        app.handle(SemanticAction::InsertChar('!'));
        let screen = draw(&app, 80, 8);
        let lines: Vec<&str> = screen.lines().collect();
        assert!(lines[0].contains("\u{e7a8} main.rs [+]"), "{screen}");
        assert!(!lines.last().unwrap().contains("main.rs"), "{screen}");
        assert!(!lines.last().unwrap().contains("[+]"), "{screen}");
    }

    #[test]
    fn a_single_untitled_tab_shows_no_name_on_the_title_not_the_status_bar() {
        let app = App::new(Buffer::from_text("hello\n"), None);
        let screen = draw(&app, 80, 8);
        let lines: Vec<&str> = screen.lines().collect();
        assert!(lines[0].contains("[No Name]"), "{screen}");
        assert!(!lines.last().unwrap().contains("[No Name]"), "{screen}");
        assert!(lines.last().unwrap().contains("NORMAL"), "{screen}");
    }

    #[test]
    fn pane_title_shows_an_icon_only_for_a_known_file_type() {
        use ratatui::style::{Color, Modifier};

        let draw_title = |app: &App| {
            let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
            terminal.draw(|frame| render(frame, app)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            let title: String = (0..40).map(|x| buffer[(x, 0)].symbol()).collect();
            (title, buffer)
        };

        let (title, buffer) = draw_title(&App::new(
            Buffer::from_text("fn main() {}\n"),
            Some("hello.rs".into()),
        ));
        assert!(title.contains("\u{e7a8} hello.rs"), "{title}");
        let icon_x = (0..40)
            .find(|x| buffer[(*x, 0)].symbol() == "\u{e7a8}")
            .unwrap();
        let icon = &buffer[(icon_x, 0)];
        assert_eq!(icon.fg, Color::Rgb(0xde, 0xa5, 0x84));
        let name = &buffer[(icon_x + 2, 0)];
        assert_eq!(name.symbol(), "h");
        assert!(name.modifier.contains(Modifier::BOLD));

        let (title, _) = draw_title(&App::new(
            Buffer::from_text("x\n"),
            Some("notes.txt".into()),
        ));
        assert!(title.contains("notes.txt"), "{title}");
        assert!(!title.contains('\u{f15b}'), "{title}");
        assert!(!title.contains('\u{e7a8}'), "{title}");

        let (title, _) = draw_title(&App::new(Buffer::new(), None));
        assert!(title.contains("[No Name]"), "{title}");
        assert!(!title.contains('\u{f15b}'), "{title}");
    }

    #[test]
    fn each_pane_draws_its_tabs_on_the_title_row() {
        use ratatui::style::Modifier;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("duckx-ui-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("lib.rs"), "fn lib() {}\n").unwrap();

        let mut app = App::new(Buffer::new(), None);
        app.explorer = Explorer::new(dir.clone());
        app.explorer.open = true;
        app.explorer.focused = true;
        app.handle_event(AppEvent::TreeScanned {
            root: dir.clone(),
            entries: vec![
                FileEntry {
                    name: "main.rs".into(),
                    depth: 1,
                    path: PathBuf::from("main.rs"),
                    is_dir: false,
                },
                FileEntry {
                    name: "lib.rs".into(),
                    depth: 1,
                    path: PathBuf::from("lib.rs"),
                    is_dir: false,
                },
            ],
        });
        let open = |app: &mut App| {
            app.explorer.focused = true;
            app.handle(SemanticAction::Sidebar(SidebarAction::Activate));
            for job in app.take_jobs() {
                let event = crate::jobs::run(job);
                app.handle_event(event);
            }
        };
        open(&mut app);
        app.handle(SemanticAction::Sidebar(SidebarAction::Down {
            extend: false,
        }));
        open(&mut app);

        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let title: String = (0..60).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(title.contains("main.rs"), "{title}");
        assert!(title.contains("lib.rs"), "{title}");
        let main_x = (0..60).find(|x| buffer[(*x, 0)].symbol() == "m").unwrap();
        let lib_x = (0..60).find(|x| buffer[(*x, 0)].symbol() == "l").unwrap();
        assert!(lib_x > main_x, "{title}");
        assert!(!buffer[(main_x, 0)].modifier.contains(Modifier::BOLD));
        assert!(buffer[(lib_x, 0)].modifier.contains(Modifier::BOLD));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsaved_prompt_is_a_rounded_dialog() {
        use ratatui::style::Modifier;

        let mut app = App::new(Buffer::from_text("hi"), Some("src/main.rs".into()));
        app.handle(SemanticAction::InsertChar('!'));
        app.handle(SemanticAction::Quit);
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y: u16| -> String { (0..80).map(|x| buffer[(x, y)].symbol()).collect() };
        let screen = (0..16).map(|y| row(y)).collect::<Vec<_>>().join("\n");
        assert!(screen.contains("Unsaved"), "{screen}");
        assert!(screen.contains("before quitting"), "{screen}");
        assert!(screen.contains("Yes"), "{screen}");
        assert!(screen.contains("No"), "{screen}");
        assert!(screen.contains("Cancel"), "{screen}");
        assert!(!screen.contains("don't save"), "{screen}");
        assert!(!screen.contains("Esc"), "{screen}");
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(screen.contains(corner), "missing rounded corner {corner}");
        }
        for square in ["┌", "┐", "└", "┘"] {
            assert!(!screen.contains(square), "found square corner {square}");
        }

        let message_y = (0..16)
            .find(|y| row(*y).contains("before quitting"))
            .unwrap();
        let message = row(message_y);
        let left = message.find('│').unwrap();
        let right = message.rfind('│').unwrap();
        let inside = &message[left + '│'.len_utf8()..right];
        let lead = inside.chars().take_while(|ch| *ch == ' ').count();
        let trail = inside.chars().rev().take_while(|ch| *ch == ' ').count();
        assert_eq!(lead, 1, "message padding: {inside:?}");
        assert!(trail >= 1, "message padding: {inside:?}");
        let top = (0..message_y)
            .rev()
            .find(|y| row(*y).contains('╭'))
            .unwrap();
        assert_eq!(
            message_y,
            top + 1,
            "message sits on the row under the border"
        );
        let buttons_y = (0..16).find(|y| row(*y).contains("Cancel")).unwrap();
        let bottom = (buttons_y + 1..16).find(|y| row(*y).contains('╰')).unwrap();
        assert_eq!(
            bottom,
            buttons_y + 1,
            "buttons sit on the row above the border"
        );

        let buttons = row(buttons_y);
        let bleft = buttons.find('│').unwrap();
        let binside = &buttons[bleft + '│'.len_utf8()..buttons.rfind('│').unwrap()];
        let lead = binside.chars().take_while(|ch| *ch == ' ').count();
        let trail = binside.chars().rev().take_while(|ch| *ch == ' ').count();
        assert!(
            (lead as isize - trail as isize).abs() <= 1,
            "buttons should be centered: {binside:?}"
        );
        let column = |text: &str, needle: &str| -> u16 {
            text[..text.find(needle).unwrap()].chars().count() as u16
        };
        let y_cell = &buffer[(column(&buttons, "Yes"), buttons_y)];
        assert!(y_cell.modifier.contains(Modifier::UNDERLINED), "{y_cell:?}");
        assert_ne!(y_cell.bg, ratatui::style::Color::Reset, "{y_cell:?}");
        let n_cell = &buffer[(column(&buttons, "No"), buttons_y)];
        assert!(n_cell.modifier.contains(Modifier::UNDERLINED), "{n_cell:?}");
        assert_eq!(n_cell.bg, app.styles().editor_bg, "{n_cell:?}");
        let c_cell = &buffer[(column(&buttons, "Cancel"), buttons_y)];
        assert!(
            !c_cell.modifier.contains(Modifier::UNDERLINED),
            "{c_cell:?}"
        );
    }

    #[test]
    fn hover_popup_uses_rounded_corners() {
        let mut app = App::new(
            Buffer::from_text("fn main() {}\n"),
            Some(PathBuf::from("src/main.rs")),
        );
        app.handle_lsp(crate::lsp::LspEvent::Features {
            group: "rust-analyzer".into(),
            hover: true,
            definition: true,
            completion: true,
            triggers: vec![".".into()],
            resolve: false,
            signature: false,
            rename: false,
            format: false,
            references: true,
            code_action: false,
            action_resolve: false,
        });
        app.handle(SemanticAction::Hover);
        let token = app
            .take_lsp_requests()
            .into_iter()
            .find_map(|request| match request {
                crate::lsp::LspRequest::Query { token, .. } => Some(token),
                _ => None,
            });
        app.handle_lsp(crate::lsp::LspEvent::Hover {
            token: token.expect("hover query"),
            text: Some("fn main".into()),
        });
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("Hover"), "{screen}");
        app.handle(SemanticAction::Complete);
        let token = app
            .take_lsp_requests()
            .into_iter()
            .find_map(|request| match request {
                crate::lsp::LspRequest::Query { token, .. } => Some(token),
                _ => None,
            });
        app.handle_lsp(crate::lsp::LspEvent::Completion {
            token: token.expect("completion query"),
            incomplete: false,
            items: vec![crate::lsp::protocol::CompletionItem {
                label: "println".into(),
                detail: "fn".into(),
                filter: "println".into(),
                insert: "println!".into(),
                kind: String::new(),
                docs: String::new(),
                snippet: false,
                resolve: None,
                replace: None,
                extra: Vec::new(),
            }],
        });
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("Completion"), "{screen}");
        assert!(screen.contains("println"), "{screen}");
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(screen.contains(corner), "missing {corner}\n{screen}");
        }
        for square in ["┌", "┐", "└", "┘"] {
            assert!(!screen.contains(square), "{screen}");
        }
    }

    #[test]
    fn references_popup_uses_rounded_corners() {
        let mut app = App::new(
            Buffer::from_text("fn main() {\n    work();\n}\nfn work() {}\n"),
            Some(PathBuf::from("src/main.rs")),
        );
        app.handle_lsp(crate::lsp::LspEvent::Features {
            group: "rust-analyzer".into(),
            hover: false,
            definition: false,
            completion: false,
            triggers: Vec::new(),
            resolve: false,
            signature: false,
            rename: false,
            format: false,
            references: true,
            code_action: false,
            action_resolve: false,
        });
        app.handle(SemanticAction::GotoReferences);
        let token = app
            .take_lsp_requests()
            .into_iter()
            .find_map(|request| match request {
                crate::lsp::LspRequest::Query { token, .. } => Some(token),
                _ => None,
            });
        let place = |line, character| crate::lsp::protocol::JumpTarget {
            path: PathBuf::from("src/main.rs"),
            line,
            character,
            end_line: line,
            end_character: character + 4,
            encoding: crate::lsp::position::Encoding::Utf8,
        };
        app.handle_lsp(crate::lsp::LspEvent::References {
            token: token.expect("references query"),
            locations: vec![place(1, 4), place(3, 3)],
        });
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("References"), "{screen}");
        assert!(screen.contains("work()"), "{screen}");
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(screen.contains(corner), "missing {corner}\n{screen}");
        }
        for square in ["┌", "┐", "└", "┘"] {
            assert!(!screen.contains(square), "{screen}");
        }
    }

    #[test]
    fn panel_borders_are_rounded() {
        let mut app = App::new(Buffer::from_text("hi"), Some("src/main.rs".into()));
        app.handle(SemanticAction::InsertChar('!'));
        app.handle(SemanticAction::Quit);
        let screen = draw(&app, 80, 16);
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(screen.contains(corner), "missing rounded corner {corner}");
        }
        for square in ["┌", "┐", "└", "┘"] {
            assert!(!screen.contains(square), "found square corner {square}");
        }
    }

    fn submit(app: &mut App, input: &str) {
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            input.into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
    }

    fn rows(screen: &str) -> Vec<&str> {
        screen.split('\n').collect()
    }

    #[test]
    fn preview_draws_tables_and_a_scrollbar_inside_the_panel() {
        let mut text = String::from("| key | action |\n| --- | --- |\n| a | open |\n\n");
        for n in 0..40 {
            text.push_str(&format!("line {n}\n\n"));
        }
        let mut app = App::new(Buffer::from_text(&text), Some("notes.md".into()));
        submit(&mut app, "preview split-right");
        let screen = draw(&app, 80, 16);
        assert!(screen.contains("╭─────┬────────╮"), "{screen}");
        assert!(screen.contains("│ key │ action │"), "{screen}");
        assert!(screen.contains("├─────┼────────┤"), "{screen}");
        let lines = rows(&screen);
        let thumb = lines.iter().filter(|row| row.contains('▐')).count();
        assert!(thumb >= 1, "scrollbar thumb\n{screen}");
        for row in &lines[1..lines.len() - 2] {
            if row.contains('▐') {
                assert!(
                    row.trim_end().ends_with("▐│"),
                    "thumb sits inside the border: {row}"
                );
            }
        }
    }

    #[test]
    fn markdown_preview_draws_a_rounded_live_panel_beside_the_source() {
        let mut app = App::new(
            Buffer::from_text("# Header"),
            Some("ARCHITECTURE.md".into()),
        );
        submit(&mut app, "preview split-right");
        let screen = draw(&app, 80, 16);
        let lines = rows(&screen);
        assert!(screen.contains("ARCHITECTURE.md · preview"), "{screen}");
        assert!(
            screen.contains("# Header"),
            "the source keeps its text\n{screen}"
        );
        let preview_row = lines
            .iter()
            .find(|row| row.contains("│ Header"))
            .unwrap_or_else(|| panic!("rendered heading without #\n{screen}"));
        assert!(!preview_row.contains("│ # Header"), "{screen}");
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(screen.contains(corner), "{corner}\n{screen}");
        }
        assert!(!screen.contains("preview here"));
        let left = lines[1].split('│').next().unwrap_or("");
        assert!(
            !left.contains('╭'),
            "the source canvas stays borderless\n{screen}"
        );
        assert!(screen.contains("NORMAL"), "{screen}");

        app.handle(SemanticAction::Move {
            movement: crate::buffer::Movement::DocumentEnd,
            extend: false,
        });
        app.handle(SemanticAction::InsertText(
            "\n\nSome **bold** text\n\n- item".into(),
        ));
        let screen = draw(&app, 80, 16);
        assert!(
            screen.contains("Some bold text"),
            "unsaved edits render\n{screen}"
        );
        assert!(screen.contains("• item"), "{screen}");
        assert!(screen.contains("[+]"), "{screen}");

        submit(&mut app, "preview split-down");
        let screen = draw(&app, 80, 20);
        let top = rows(&screen)
            .iter()
            .position(|row| row.contains("ARCHITECTURE.md · preview"))
            .expect("preview title");
        assert!(top > 2, "split-down puts the preview below\n{screen}");
        assert_eq!(screen.matches("· preview").count(), 1, "{screen}");
    }

    #[test]
    fn bare_preview_shows_a_rounded_arrow_picker() {
        let mut app = App::new(Buffer::from_text("# Header"), Some("README.md".into()));
        submit(&mut app, "preview");
        let screen = draw(&app, 80, 20);
        for label in ["↑ Up", "↓ Down", "← Left", "Right →", "Preview README.md"] {
            assert!(screen.contains(label), "{label}\n{screen}");
        }
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(screen.contains(corner), "{corner}\n{screen}");
        }
        for square in ["┌", "┐", "└", "┘"] {
            assert!(!screen.contains(square), "{square}\n{screen}");
        }
        let rows = rows(&screen);
        let up = rows.iter().position(|row| row.contains("↑ Up")).unwrap();
        let middle = rows.iter().position(|row| row.contains("← Left")).unwrap();
        let down = rows.iter().position(|row| row.contains("↓ Down")).unwrap();
        assert!(up < middle && middle < down, "{screen}");
        assert!(rows[middle].contains("Right →"), "{screen}");

        app.handle(SemanticAction::PreviewSide(
            crate::action::PreviewSideAction::Choose(crate::action::Side::Left),
        ));
        let screen = draw(&app, 80, 20);
        assert!(!screen.contains("↑ Up"), "{screen}");
        let row = rows_owned(&screen)
            .into_iter()
            .find(|row| row.contains("README.md · preview"))
            .unwrap();
        assert!(
            row.starts_with('╭'),
            "the preview sits on the left\n{screen}"
        );
    }

    fn rows_owned(screen: &str) -> Vec<String> {
        screen.split('\n').map(str::to_string).collect()
    }

    fn app_with_sidebar() -> App {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.explorer = Explorer::new(PathBuf::from("/work/duckx-code"));
        app.handle(SemanticAction::ToggleSidebar);
        let entry = |path: &str, is_dir| {
            let path = PathBuf::from(path);
            FileEntry {
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                depth: path.components().count(),
                path,
                is_dir,
            }
        };
        app.handle_event(AppEvent::TreeScanned {
            root: app.explorer.root.clone(),
            entries: vec![
                entry("src", true),
                entry("src/main.rs", false),
                entry("Cargo.toml", false),
            ],
        });
        app.handle_event(AppEvent::GitStatus {
            root: app.explorer.root.clone(),
            statuses: [(PathBuf::from("Cargo.toml"), GitStatus::Modified)].into(),
        });
        app
    }

    #[test]
    fn sidebar_shows_filter_root_tree_and_git_status() {
        let mut app = app_with_sidebar();
        app.handle(SemanticAction::Sidebar(SidebarAction::Expand {
            extend: false,
        }));
        let screen = draw(&app, 80, 12);
        let lines: Vec<&str> = screen.lines().collect();
        assert!(lines[0].starts_with('╭') && !lines[0].contains("Explorer"));
        assert!(lines[1].starts_with("│ \u{f002} ") && lines[1].contains("3/3"));
        assert!(!lines[1].contains('❯'));
        assert!(lines[3].contains("duckx-code"));
        assert!(lines[4].contains("├╴\u{f07c} src"));
        assert!(lines[5].contains("│ └╴\u{e7a8} main.rs"));
        assert!(lines[6].contains("└╴\u{e615} Cargo.toml"));
        let cargo = lines[6].chars().take(30).collect::<String>();
        assert!(cargo.trim_end().ends_with('M'), "{cargo:?}");
        assert!(lines[0].chars().nth(30).is_some_and(|c| c != '╮'));
        assert!(lines[11].contains("NORMAL"));
    }

    #[test]
    fn split_right_draws_both_panes_and_a_divider() {
        let mut app = App::new(Buffer::from_text("alpha\n"), None);
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "split-right".into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
        let screen = draw(&app, 40, 8);
        assert!(screen.contains("alpha"), "{screen}");
        assert!(screen.contains('│'), "{screen}");
        assert!(!screen.contains('┌'));
    }

    #[test]
    fn closed_sidebar_takes_no_space() {
        let mut app = app_with_sidebar();
        app.handle(SemanticAction::ToggleSidebar);
        assert!(!app.explorer.open);
        let screen = draw(&app, 60, 5);
        let lines: Vec<&str> = screen.lines().collect();
        assert!(!screen.contains("Explorer"));
        assert!(lines[0].contains("[No Name]"));
        assert!(lines[1].starts_with("   1 fn main()"));
    }

    #[test]
    fn each_pane_shows_its_file_name() {
        let mut app = App::new(Buffer::from_text("alpha\n"), Some("src/main.rs".into()));
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "split-down".into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));

        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let screen = (0..10)
            .map(|y| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        let lines: Vec<&str> = screen.lines().collect();
        assert!(lines[0].contains("\u{e7a8} main.rs"), "{screen}");
        assert!(
            lines.iter().any(|line| line.contains("[No Name]")),
            "{screen}"
        );
        assert!(!lines[0].contains('╭'), "{screen}");

        let name_x = (0..40)
            .find(|x| buffer[(*x, 0)].symbol() == "m")
            .expect("file name");
        let original = buffer[(name_x, 0)].style();
        assert!(
            !original
                .add_modifier
                .contains(ratatui::style::Modifier::BOLD)
        );
        let active_row = lines
            .iter()
            .position(|line| line.contains("[No Name]"))
            .unwrap();
        let active = buffer[(1, active_row as u16)].style();
        assert!(active.add_modifier.contains(ratatui::style::Modifier::BOLD));
    }

    #[test]
    fn rendering_tiny_terminals_does_not_panic() {
        let mut app = App::new(Buffer::from_text("日本語\tx\n"), None);
        app.handle(SemanticAction::OpenCommandBar);
        for (w, h) in [(0, 0), (1, 1), (5, 2), (19, 3), (20, 4), (30, 6)] {
            draw(&app, w, h);
        }
        let mut app = app_with_sidebar();
        for (w, h) in [(0, 0), (1, 1), (5, 2), (19, 3), (20, 4), (30, 6)] {
            draw(&app, w, h);
        }
        app.handle(SemanticAction::Sidebar(SidebarAction::FilterInsert(
            "main".into(),
        )));
        draw(&app, 20, 4);
    }

    #[test]
    fn about_page_shows_the_duck_and_rounded_corners() {
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "about".into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
        assert_eq!(app.focus(), crate::action::Focus::About);

        let screen = draw(&app, 80, 24);
        assert!(screen.contains("About"), "{screen}");
        assert!(screen.contains("▄▀▀▀▀▀▄"), "{screen}");
        assert!(screen.contains("CODE"), "{screen}");
        assert!(screen.contains("Duckx Code"), "{screen}");
        let lines: Vec<&str> = screen.lines().collect();
        let column = |line: &str, needle: &str| {
            let byte = line.find(needle).unwrap();
            line[..byte].chars().count()
        };
        let top = lines
            .iter()
            .position(|line| line.contains("▄▀▀▀▀▀▄"))
            .unwrap();
        let code = lines.iter().position(|line| line.contains("CODE")).unwrap();
        let wing = lines
            .iter()
            .position(|line| line.contains("█▀▀▀▀▀▀"))
            .unwrap();
        let beak = column(lines[top], "▄");
        assert_eq!(
            column(lines[code], "CODE") as isize - beak as isize,
            8,
            "{screen}"
        );
        assert_eq!(
            beak as isize - column(lines[wing], "█") as isize,
            6,
            "{screen}"
        );
        assert!(screen.contains(env!("CARGO_PKG_VERSION")), "{screen}");
        assert!(screen.contains("75%"), "{screen}");
        assert!(screen.contains("esc"), "{screen}");
        assert!(screen.contains("ABOUT"), "{screen}");
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(screen.contains(corner), "missing rounded corner {corner}");
        }
        for square in ["┌", "┐", "└", "┘"] {
            assert!(!screen.contains(square), "found square corner {square}");
        }
        for (w, h) in [(8, 4), (20, 8), (40, 12), (80, 24)] {
            draw(&app, w, h);
        }
    }

    #[test]
    fn settings_page_is_a_rounded_preview() {
        use crate::action::SettingsAction;

        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "config".into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
        assert_eq!(app.focus(), crate::action::Focus::Settings);

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y: u16| -> String { (0..80).map(|x| buffer[(x, y)].symbol()).collect() };
        let screen = (0..24).map(|y| row(y)).collect::<Vec<_>>().join("\n");
        assert!(screen.contains("Settings"), "{screen}");
        assert!(screen.contains("Editor"), "{screen}");
        assert!(screen.contains("Appearance"), "{screen}");
        assert!(screen.contains("Tab width"), "{screen}");
        assert!(screen.contains("│"), "{screen}");
        assert!(screen.contains("enter"), "{screen}");
        assert!(screen.contains("esc"), "{screen}");
        assert!(screen.contains("back"), "{screen}");
        assert!(row(23).contains("SETTINGS"), "{screen}");
        for corner in ["╭", "╮", "╰", "╯"] {
            assert!(screen.contains(corner), "missing rounded corner {corner}");
        }
        for square in ["┌", "┐", "└", "┘"] {
            assert!(!screen.contains(square), "found square corner {square}");
        }

        let editor = (0..24).find(|y| row(*y).contains("Editor")).unwrap();
        let appearance = (0..24).find(|y| row(*y).contains("Appearance")).unwrap();
        let col = row(editor).find("Editor").unwrap() as u16;
        assert_eq!(buffer[(col, editor)].bg, app.styles().sidebar_selected);
        let other = row(appearance).find("Appearance").unwrap() as u16;
        assert_ne!(
            buffer[(other, appearance)].bg,
            app.styles().sidebar_selected
        );
        let tab = (0..24).find(|y| row(*y).contains("Tab width")).unwrap();
        let tab_col = row(tab).find("Tab width").unwrap() as u16;
        assert_ne!(buffer[(tab_col, tab)].bg, app.styles().sidebar_selected);

        for (w, h) in [(8, 4), (20, 6), (40, 10), (80, 24)] {
            draw(&app, w, h);
        }
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("Tab width"), "{screen}");
        // Each row shows its detail line when every Editor row fits twice over.
        let tall = draw(&app, 80, 30);
        assert!(tall.contains("Spaces inserted for a Tab."), "{tall}");
        assert!(screen.contains("4"), "{screen}");
        assert!(screen.contains("Appearance"), "{screen}");
        let opened = draw(&app, 80, 24);
        let tab_line = opened
            .lines()
            .find(|line| line.contains("Tab width"))
            .unwrap();
        assert!(tab_line.contains('4'), "{tab_line}");
        assert!(tab_line.contains('▾'), "{tab_line}");

        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Back,
        ));
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Down,
        ));
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("Color theme"), "{screen}");
        assert!(screen.contains("Tokyo Night"), "{screen}");
        assert!(screen.contains('▾'), "{screen}");
        assert!(screen.contains("Syntax colors"), "{screen}");
        assert!(screen.contains("fn"), "{screen}");
        assert!(!screen.contains("Placeholders"), "{screen}");
        assert!(!screen.contains("Tab width"), "{screen}");

        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        let screen = draw(&app, 80, 24);
        assert!(screen.contains('▴'), "{screen}");
        assert!(screen.contains("Catppuccin Latte"), "{screen}");
        assert!(screen.contains("Catppuccin Frappé"), "{screen}");
        assert!(screen.contains("Catppuccin Macchiato"), "{screen}");
        assert!(screen.contains("Catppuccin Mocha"), "{screen}");
        assert!(screen.contains("↑↓ move  enter select  esc"), "{screen}");
        assert!(screen.contains('╭'), "{screen}");
        for square in ["┌", "┐", "└", "┘"] {
            assert!(!screen.contains(square), "found square corner {square}");
        }
        assert_eq!(app.appearance.color.id, "tokyo-night");
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Down,
        ));
        assert_eq!(app.appearance.color.id, "catppuccin-latte");
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Back,
        ));
        assert_eq!(app.appearance.color.id, "tokyo-night");
        assert!(
            app.settings
                .as_ref()
                .is_some_and(|page| page.menu.is_none())
        );

        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Down,
        ));
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        assert_eq!(app.appearance.color.id, "catppuccin-latte");
        assert!(
            app.settings
                .as_ref()
                .is_some_and(|page| page.menu.is_none())
        );
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("Catppuccin Latte"), "{screen}");
        assert!(!screen.contains("Catppuccin Mocha"), "{screen}");

        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Down,
        ));
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Down,
        ));
        app.handle(SemanticAction::Settings(
            crate::action::SettingsAction::Enter,
        ));
        assert_eq!(app.appearance.syntax.id, "catppuccin-latte");
        assert_eq!(app.appearance.color.id, "catppuccin-latte");
    }

    #[test]
    fn explorer_command_bar_hides_editor_commands() {
        let mut app = app_with_sidebar();
        app.handle(SemanticAction::OpenCommandBar);
        let screen = draw(&app, 90, 18);
        assert!(screen.contains("select"), "{screen}");
        assert!(screen.contains("filter"), "{screen}");
        assert!(!screen.contains("delete"), "{screen}");
        assert!(screen.contains("Enter FILE mode"), "{screen}");
        assert!(screen.contains("new-file <path>"), "{screen}");
        // `new-folder` is still offered (see command catalog tests) but may sit
        // on the next page of this list after `filter` was added.
        assert!(!screen.contains("goto"), "{screen}");
        assert!(!screen.contains("split-right"), "{screen}");

        app.command_bar = None;
        app.explorer.selecting = true;
        app.handle(SemanticAction::OpenCommandBar);
        let screen = draw(&app, 90, 18);
        assert!(screen.contains("delete"), "{screen}");
        assert!(screen.contains("move"), "{screen}");
        assert!(screen.contains("filter"), "{screen}");
    }

    #[test]
    fn vim_explorer_status_hints_show_select_and_filter() {
        let mut app = app_with_sidebar();
        app.editor_prefs.modeless = false;
        app.editor_prefs.key_style = crate::modal::KeyStyle::Vim;
        let screen = draw(&app, 100, 16);
        assert!(screen.contains("select"), "{screen}");
        assert!(screen.contains("filter"), "{screen}");
        assert!(screen.contains("commands"), "{screen}");
        // Letters in the names are highlighted (the key to press).
        assert!(
            screen.contains("select") && screen.contains("filter"),
            "{screen}"
        );

        app.explorer.selecting = true;
        let screen = draw(&app, 100, 16);
        assert!(screen.contains("filter"), "{screen}");
        assert!(screen.contains("commands"), "{screen}");

        app.explorer.selecting = false;
        app.editor_prefs.key_style = crate::modal::KeyStyle::Mnemonic;
        let screen = draw(&app, 100, 16);
        assert!(!screen.contains("select"), "{screen}");
        assert!(!screen.contains("filter"), "{screen}");
        assert!(!screen.contains("commands"), "{screen}");
    }

    #[test]
    fn rust_fn_uses_the_keyword_color_and_selection_keeps_it() {
        use crate::theme::SyntaxRole;

        let mut app = App::new(
            Buffer::from_text("fn main() {}\n"),
            Some("src/main.rs".into()),
        );
        for job in app.take_jobs() {
            app.handle_event(crate::jobs::run(job));
        }
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let keyword = app.appearance.syntax.color(SyntaxRole::Keyword);
        let found = (0..40u16).find_map(|x| {
            (0..8u16).find_map(|y| {
                let cell = &buffer[(x, y)];
                (cell.symbol() == "f" && cell.fg == keyword).then_some((x, y))
            })
        });
        let (x, y) = found.expect("fn should be painted with the keyword color");
        assert_eq!(buffer[(x + 1, y)].symbol(), "n");
        assert_eq!(buffer[(x + 1, y)].fg, keyword);

        app.buffer_mut().select_span(0, 2);
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let cell = &buffer[(x, y)];
        assert_eq!(cell.fg, keyword);
        let selection = app.styles().selection.bg.expect("selection background");
        assert_eq!(cell.bg, selection);
    }

    #[test]
    fn diagnostics_mark_the_gutter_underline_the_range_and_fill_the_status_bar() {
        use crate::lsp::{Diagnostic, LspEvent, ServerStatus, Severity};
        use ratatui::style::Modifier;

        let mut app = App::new(
            Buffer::from_text("let x = 1;\nlet y = 2;\n"),
            Some(PathBuf::from("main.rs")),
        );
        app.take_lsp_requests();
        let path = app.path().unwrap().to_path_buf();
        app.handle_lsp(LspEvent::Diagnostics {
            path,
            version: 1,
            diagnostics: vec![Diagnostic {
                start: 15,
                end: 16,
                severity: Severity::Warning,
                message: "unused variable: `y`".into(),
                source: None,
                code: None,
            }],
        });
        app.handle_lsp(LspEvent::Status {
            group: "rust-analyzer".into(),
            name: "rust-analyzer".into(),
            status: ServerStatus::Ready,
        });
        app.handle(SemanticAction::GotoDiagnostic { next: true });

        let mut terminal = Terminal::new(TestBackend::new(160, 6)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row = |y: u16| -> String { (0..160).map(|x| buffer[(x, y)].symbol()).collect() };
        let warning = app.styles().diagnostic_warning;

        let line_two = (0..6)
            .find(|y| row(*y).contains("let y"))
            .expect("second line drawn");
        let text = row(line_two);
        assert!(text.trim_start().starts_with("W"), "{text}");
        let marker_x = (0..160)
            .find(|x| buffer[(*x, line_two)].symbol() == "W")
            .unwrap();
        assert_eq!(buffer[(marker_x, line_two)].fg, warning);
        let first = (0..6).find(|y| row(*y).contains("let x")).unwrap();
        assert!(!row(first).contains('W'), "{}", row(first));

        let y_x = (0..160)
            .find(|x| buffer[(*x, line_two)].symbol() == "y")
            .unwrap();
        let cell = &buffer[(y_x, line_two)];
        assert!(cell.modifier.contains(Modifier::BOLD));
        assert_eq!(cell.fg, warning);
        assert!(!cell.modifier.contains(Modifier::UNDERLINED));
        assert!(
            !buffer[(y_x - 1, line_two)]
                .modifier
                .contains(Modifier::BOLD)
        );

        let status = row(5);
        assert!(!status.contains("unused variable"), "{status}");
        assert!(status.contains("W 1"), "{status}");
        assert!(status.contains("rust-analyzer"), "{status}");

        let bar = row(4);
        assert!(bar.contains("unused variable: `y`"), "{bar}");
        assert!(bar.trim_end().ends_with('1'), "{bar}");
        let message_x = (0..160)
            .find(|x| buffer[(*x, 4)].symbol() == "u")
            .expect("message on the diagnostic row");
        assert_eq!(buffer[(message_x, 4)].bg, warning);
        assert_eq!(buffer[(message_x, 4)].fg, ratatui::style::Color::Black);
    }

    #[test]
    fn diff_gutter_paints_changes_in_the_git_colors() {
        use crate::action::{CommandBarAction, SemanticAction};
        use crate::jobs::{AppEvent, Job};
        use crate::services::git::{DiffResult, diff_lines};

        let mut app = App::new(
            Buffer::from_text("keep\nchanged\nnext\nadded\n"),
            Some("a.rs".into()),
        );
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "diff".into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
        let (tab_id, path, generation, fingerprint) = app
            .take_jobs()
            .into_iter()
            .find_map(|job| match job {
                Job::GitDiff {
                    tab_id,
                    path,
                    generation,
                    fingerprint,
                    ..
                } => Some((tab_id, path, generation, fingerprint)),
                _ => None,
            })
            .expect("diff job");
        app.handle_event(AppEvent::GitDiff {
            tab_id,
            path,
            generation,
            fingerprint,
            result: DiffResult::Diff(diff_lines(
                &["keep".into(), "old".into(), "gone".into(), "next".into()],
                &[
                    "keep".into(),
                    "changed".into(),
                    "next".into(),
                    "added".into(),
                ],
            )),
        });

        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row = |y: u16| -> String { (0..80).map(|x| buffer[(x, y)].symbol()).collect() };
        let at = |text: &str| {
            (0..8)
                .find(|y| row(*y).contains(text))
                .unwrap_or_else(|| panic!("{text} missing in {}", row(1)))
        };
        let changed = at("changed");
        let next = at("next");
        let added = at("added");
        assert_eq!(buffer[(0, changed)].symbol(), "┃");
        assert_eq!(buffer[(0, changed)].fg, app.styles().git_modified);
        assert_eq!(buffer[(0, next)].symbol(), "‾");
        assert_eq!(buffer[(0, next)].fg, app.styles().git_deleted);
        assert_eq!(buffer[(0, added)].symbol(), "┃");
        assert_eq!(buffer[(0, added)].fg, app.styles().git_added);
        assert!(row(7).contains("diff"), "{}", row(7));

        let mut counted = App::new(Buffer::from_text("a\nd\n"), Some("b.rs".into()));
        counted.handle(SemanticAction::OpenCommandBar);
        counted.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            "diff".into(),
        )));
        counted.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
        let (tab_id, path, generation, fingerprint) = counted
            .take_jobs()
            .into_iter()
            .find_map(|job| match job {
                Job::GitDiff {
                    tab_id,
                    path,
                    generation,
                    fingerprint,
                    ..
                } => Some((tab_id, path, generation, fingerprint)),
                _ => None,
            })
            .unwrap();
        counted.handle_event(AppEvent::GitDiff {
            tab_id,
            path,
            generation,
            fingerprint,
            result: DiffResult::Diff(diff_lines(
                &["a".into(), "b".into(), "c".into(), "d".into()],
                &["a".into(), "d".into()],
            )),
        });
        terminal.draw(|frame| render(frame, &counted)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row = |y: u16| -> String { (0..80).map(|x| buffer[(x, y)].symbol()).collect() };
        let deleted = (0..8).find(|y| row(*y).contains('d')).unwrap();
        assert_eq!(buffer[(0, deleted)].symbol(), "2");
        assert_eq!(buffer[(0, deleted)].fg, counted.styles().git_deleted);
    }

    #[test]
    fn sticky_selection_stays_highlighted_after_the_cursor_moves() {
        let mut app = App::new(Buffer::from_text("hello world\nnext"), None);
        app.buffer_mut().select_span(0, 5);
        app.handle(SemanticAction::Move {
            movement: crate::buffer::Movement::Down,
            extend: false,
        });
        assert!(draw(&app, 60, 8).contains("5 selected"));

        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = (0..8)
            .find(|y| {
                (0..60)
                    .map(|x| buffer[(x, *y)].symbol())
                    .collect::<String>()
                    .contains("hello world")
            })
            .unwrap();
        let line: String = (0..60).map(|x| buffer[(x, row)].symbol()).collect();
        let h = line[..line.find("hello").unwrap()].chars().count() as u16;
        let selected = app.styles().selection.bg;
        assert_eq!(buffer[(h, row)].bg, selected.unwrap());
        assert_ne!(buffer[(h + 6, row)].bg, selected.unwrap());

        app.handle(SemanticAction::Deselect);
        assert!(!draw(&app, 60, 8).contains("selected"));
    }

    /// Two side-by-side `[No Name]` splits, the left one focused, PANE mode on with
    /// the candidate moved to the right (borderless) split.
    fn pane_mode_on_the_right_split(width: u16, height: u16) -> App {
        use crate::action::{PaneDirection, PaneSelectAction};
        let mut app = App::new(Buffer::from_text("left"), None);
        app.set_screen_size(width, height);
        submit(&mut app, "split-right");
        app.handle(SemanticAction::FocusAdjacent(PaneDirection::Left));
        app.handle(SemanticAction::FocusPrefix);
        app.handle(SemanticAction::PaneSelect(PaneSelectAction::Move(
            PaneDirection::Right,
        )));
        app
    }

    #[test]
    fn pane_mode_draws_an_amber_rounded_border_on_a_borderless_split() {
        let (width, height) = (80, 14);
        let app = pane_mode_on_the_right_split(width, height);
        let before = {
            let mut plain = App::new(Buffer::from_text("left"), None);
            plain.set_screen_size(width, height);
            submit(&mut plain, "split-right");
            draw(&plain, width, height)
        };
        assert!(!before.contains(PANE_SELECT_TITLE.trim()), "{before}");

        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let screen = draw(&app, width, height);
        let lines = rows(&screen);
        let top = lines[0];
        let title = top
            .find("▸ select")
            .expect("candidate title on the top border");
        let title_col = top[..title].chars().count() as u16;
        assert!(
            title_col > width / 2,
            "title sits on the right split: {top}"
        );

        let amber = app.styles().diagnostic_warning;
        let left_corner = (title_col - 2..title_col)
            .find(|x| buffer[(*x, 0)].symbol() == "╭")
            .expect("rounded top-left corner just before the title");
        assert_eq!(buffer[(left_corner, 0)].fg, amber);
        assert_eq!(buffer[(width - 1, 0)].symbol(), "╮");
        let bottom = (0..height)
            .rev()
            .find(|y| buffer[(width - 1, *y)].symbol() == "╯")
            .expect("rounded bottom-right corner");
        assert_eq!(buffer[(left_corner, bottom)].symbol(), "╰");
        assert_eq!(buffer[(width - 1, bottom - 1)].symbol(), "│");
        assert_eq!(buffer[(width - 1, bottom - 1)].fg, amber);
        for x in 0..left_corner.saturating_sub(1) {
            for y in 0..height {
                let cell = &buffer[(x, y)];
                let border = ["╭", "╮", "╰", "╯", "─", "│"].contains(&cell.symbol());
                assert!(
                    !(border && cell.fg == amber),
                    "left split keeps its look at {x},{y}"
                );
            }
        }
        let status = lines[height as usize - 1];
        assert!(status.contains(" PANE "), "{status}");
        assert!(status.contains("Enter select  Esc cancel"), "{status}");
        assert!(!status.contains("NORMAL"), "{status}");
        assert!(!screen.contains('┌') && !screen.contains('┐'));
    }

    #[test]
    fn pane_mode_shows_the_candidate_even_in_focus_mode() {
        use crate::action::{PaneDirection, PaneSelectAction};
        let mut app = App::new(Buffer::from_text("left\nleft two"), None);
        app.set_screen_size(80, 12);
        submit(&mut app, "split-right");
        app.handle(SemanticAction::InsertText("R\nright two".into()));
        submit(&mut app, "focus");
        assert!(app.focus_mode());
        app.handle(SemanticAction::FocusPrefix);
        let screen = draw(&app, 80, 12);
        assert!(screen.contains("▸ select"), "{screen}");
        assert!(screen.contains("right two"), "{screen}");

        app.handle(SemanticAction::PaneSelect(PaneSelectAction::Move(
            PaneDirection::Left,
        )));
        let screen = draw(&app, 80, 12);
        assert!(screen.contains("▸ select"), "{screen}");
        assert!(
            screen.contains("left two"),
            "the candidate fills the screen\n{screen}"
        );

        app.handle(SemanticAction::PaneSelect(PaneSelectAction::Cancel));
        let screen = draw(&app, 80, 12);
        assert!(!screen.contains("▸ select"), "{screen}");
        assert!(screen.contains("right two"), "{screen}");
    }

    /// Settings → Language servers with rust-analyzer running, pyright found,
    /// zls missing, and gopls stopped.
    fn servers_page(app: &mut App, row: crate::settings::SettingId) {
        use crate::lsp::{LspEvent, ServerStatus};
        app.handle_event(AppEvent::ProgramsFound(
            crate::lsp::registry::builtins()
                .iter()
                .map(|spec| {
                    let found = matches!(
                        spec.name.as_str(),
                        "rust-analyzer" | "pyright" | "gopls" | "clangd"
                    )
                    .then(|| PathBuf::from(format!("/usr/local/bin/{}", spec.command)));
                    (spec.command.clone(), found)
                })
                .collect(),
        ));
        app.handle_lsp(LspEvent::Status {
            group: "rust-analyzer".into(),
            name: "rust-analyzer".into(),
            status: ServerStatus::Ready,
        });
        app.handle_lsp(LspEvent::Status {
            group: "gopls".into(),
            name: "gopls".into(),
            status: ServerStatus::Failed("gopls exited (code 2)".into()),
        });
        let mut page = crate::settings::Page::new();
        page.section = crate::settings::sections()
            .iter()
            .position(|section| section.name == "Language servers")
            .unwrap();
        page.inside = true;
        page.row = page
            .section()
            .items
            .iter()
            .position(|item| item.id == row)
            .unwrap();
        app.settings = Some(page);
    }

    #[test]
    fn language_servers_show_where_each_program_is_and_how_it_runs() {
        use crate::settings::SettingId;
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        servers_page(&mut app, SettingId::LspServer(0));
        let screen = draw(&app, 100, 30);
        let lines: Vec<&str> = screen.lines().collect();
        let line_of = |text: &str| {
            lines
                .iter()
                .position(|line| line.contains(text))
                .unwrap_or_else(|| panic!("{text} missing:\n{screen}"))
        };
        assert!(screen.contains("Language servers"), "{screen}");
        let rust = line_of("rust-analyzer  rs");
        assert!(
            lines[rust].contains('●') && lines[rust].trim_end().ends_with("On│"),
            "{screen}"
        );
        assert!(
            lines[rust + 1].contains("/usr/local/bin/rust-analyzer · running"),
            "{screen}"
        );
        let pyright = line_of("pyright  py, pyi");
        assert!(
            lines[pyright + 1].contains("/usr/local/bin/pyright-langserver"),
            "{screen}"
        );
        let based = line_of("basedpyright");
        assert!(lines[based].contains('○'), "{screen}");
        assert!(
            lines[based + 1].contains("not found on PATH · "),
            "the install hint shows when it is missing:\n{screen}"
        );
        assert!(
            screen.contains("enter on/off    r restart    del reset"),
            "{screen}"
        );

        // Colours: running is green, stopped is red.
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let dot_x = |y: usize| {
            (0..100u16)
                .find(|x| buffer[(*x, y as u16)].symbol() == "●")
                .unwrap()
        };
        assert_eq!(
            buffer[(dot_x(rust), rust as u16)].fg,
            app.styles().git_added
        );

        app.settings.as_mut().unwrap().row = app
            .settings
            .as_ref()
            .unwrap()
            .section()
            .items
            .iter()
            .position(|item| item.id == SettingId::LspServer(6))
            .unwrap();
        let screen = draw(&app, 100, 30);
        let lines: Vec<&str> = screen.lines().collect();
        let gopls = lines
            .iter()
            .position(|line| line.contains("gopls  go"))
            .unwrap();
        assert!(
            lines[gopls + 1].contains("stopped: gopls exited (code 2)"),
            "{screen}"
        );
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let x = (0..100u16)
            .find(|x| buffer[(*x, gopls as u16)].symbol() == "●")
            .unwrap();
        assert_eq!(buffer[(x, gopls as u16)].fg, app.styles().diagnostic_error);
    }

    #[test]
    fn a_server_dot_is_green_only_when_on_and_ready() {
        use crate::settings::SettingId;
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        servers_page(&mut app, SettingId::LspServer(0));
        let dot = |app: &App, name: &str| {
            let buffer = cells(app, 100, 34);
            let y = (0..34u16)
                .find(|y| row_text(&buffer, *y).contains(name))
                .unwrap_or_else(|| panic!("{name} missing"));
            let x = (0..100u16)
                .find(|x| matches!(buffer[(*x, y)].symbol(), "●" | "○"))
                .unwrap();
            let cell = &buffer[(x, y)];
            (cell.symbol().to_string(), cell.fg)
        };
        let green = app.styles().git_added;
        let dim = app.styles().sidebar_dim.fg.expect("dim colour");

        // On and found on PATH, not started yet: ready to use.
        assert_eq!(dot(&app, "pyright  py, pyi"), ("●".into(), green));
        // On and running.
        assert_eq!(dot(&app, "rust-analyzer  rs"), ("●".into(), green));
        // On but not found.
        assert_eq!(dot(&app, "basedpyright  py"), ("○".into(), dim));

        // Off and found: hollow, the same as missing.
        app.appearance.lsp.set_server_enabled("pyright", false);
        assert_eq!(dot(&app, "pyright  py, pyi"), ("○".into(), dim));
        // Off wins over a running or failed status too.
        app.appearance
            .lsp
            .set_server_enabled("rust-analyzer", false);
        assert_eq!(dot(&app, "rust-analyzer  rs"), ("○".into(), dim));
        app.appearance.lsp.set_server_enabled("gopls", false);
        assert_eq!(dot(&app, "gopls  go"), ("○".into(), dim));
    }

    #[test]
    fn the_custom_server_fields_open_under_add_server() {
        use crate::action::SettingsAction;
        use crate::settings::SettingId;
        let mut app = App::new(Buffer::from_text("fn main() {}\n"), None);
        servers_page(&mut app, SettingId::LspAddServer);
        let screen = draw(&app, 100, 30);
        assert!(screen.contains("Add server"), "{screen}");
        assert!(
            !screen.contains("Root markers"),
            "hidden until editing:\n{screen}"
        );
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        app.handle(SemanticAction::Settings(SettingsAction::Insert(
            "taplo".into(),
        )));
        app.handle(SemanticAction::Settings(SettingsAction::Enter));
        let screen = draw(&app, 100, 30);
        for field in [
            "Name",
            "Command",
            "Arguments",
            "File extensions",
            "LSP language id",
            "Root markers",
        ] {
            assert!(screen.contains(field), "{field} missing:\n{screen}");
        }
        assert!(screen.contains("taplo  (custom · editing)"), "{screen}");
        assert!(
            screen.contains("needs a command and a file extension"),
            "{screen}"
        );
    }
}

#[cfg(test)]
mod edge_margin_tests {
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer as CellBuffer, style::Color};

    use crate::action::{CommandBarAction, SemanticAction};
    use crate::app::App;
    use crate::buffer::Buffer;
    use crate::modal::EditMode;

    const LAYOUTS: [&str; 9] = [
        "plain",
        "explorer",
        "split",
        "command bar",
        "agent",
        "explorer and agent",
        "insert",
        "visual",
        "message",
    ];

    fn app_for(name: &str, margin: bool) -> App {
        let mut app = App::new(Buffer::from_text("one\ntwo\nthree\n"), None);
        app.editor_prefs.edge_margin = margin;
        match name {
            "explorer" => app.explorer.open = true,
            "split" => {
                app.handle(SemanticAction::OpenCommandBar);
                app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
                    "split-right".into(),
                )));
                app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
            }
            "command bar" => app.handle(SemanticAction::OpenCommandBar),
            "agent" => app.agent.open = true,
            "explorer and agent" => {
                app.explorer.open = true;
                app.agent.open = true;
            }
            "insert" => app.modal_state.mode = EditMode::Insert,
            "visual" => app.modal_state.mode = EditMode::Visual { line: false },
            "message" => app.message = Some("Saved".into()),
            _ => {}
        }
        app
    }

    fn run(app: &mut App, command: &str) {
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            command.into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
    }

    /// Draws `app` the way the main loop does: the terminal size first.
    fn draw(app: &mut App, width: u16, height: u16) -> CellBuffer {
        app.set_screen_size(width, height);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| super::render(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn the_margin_is_one_blank_editor_background_cell_on_every_side() {
        for name in LAYOUTS {
            for (width, height) in [(100, 30), (60, 16), (22, 10), (23, 11)] {
                let mut app = app_for(name, true);
                let editor_bg = app.styles().editor_bg;
                let buffer = draw(&mut app, width, height);
                for y in 0..height {
                    for x in 0..width {
                        if x != 0 && y != 0 && x != width - 1 && y != height - 1 {
                            continue;
                        }
                        let cell = &buffer[(x, y)];
                        assert_eq!(cell.symbol(), " ", "{name} {width}x{height} ({x}, {y})");
                        assert_eq!(cell.bg, editor_bg, "{name} {width}x{height} ({x}, {y})");
                    }
                }
            }
        }
    }

    #[test]
    fn the_content_is_the_unmargined_screen_shifted_one_cell_in() {
        for name in LAYOUTS {
            let (width, height) = (100u16, 30u16);
            let mut with = app_for(name, true);
            let mut without = app_for(name, false);
            let margined = draw(&mut with, width, height);
            let inner = draw(&mut without, width - 2, height - 2);
            for y in 0..height - 2 {
                for x in 0..width - 2 {
                    assert_eq!(margined[(x + 1, y + 1)], inner[(x, y)], "{name} ({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn off_draws_the_whole_screen_with_no_margin() {
        for name in LAYOUTS {
            let mut app = app_for(name, false);
            let (width, height) = (100, 30);
            let drawn = draw(&mut app, width, height);
            // The same frame as the content drawn straight onto the full area.
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| super::render_content(frame, &app))
                .unwrap();
            assert_eq!(&drawn, terminal.backend().buffer(), "{name}");
            // And the layout area is the whole screen.
            assert_eq!(
                app.content_area(),
                ratatui::layout::Rect::new(0, 0, width, height)
            );
        }
    }

    #[test]
    fn a_terminal_too_small_for_the_margin_draws_none() {
        for (width, height) in [(19, 30), (100, 7), (2, 2), (1, 1), (0, 0), (3, 3)] {
            let mut with = app_for("plain", true);
            let mut without = app_for("plain", false);
            assert_eq!(
                draw(&mut with, width, height),
                draw(&mut without, width, height),
                "{width}x{height}"
            );
            assert_eq!(
                with.content_area(),
                ratatui::layout::Rect::new(0, 0, width, height)
            );
        }
    }

    #[test]
    fn the_margin_follows_the_current_editor_background() {
        let mut app = app_for("explorer", true);
        let first = draw(&mut app, 80, 24);
        assert_eq!(first[(0, 0)].bg, app.styles().editor_bg);
        app.appearance.styles.editor_bg = Color::Rgb(1, 2, 3);
        let second = draw(&mut app, 80, 24);
        for (x, y) in [
            (0, 0),
            (79, 0),
            (0, 23),
            (79, 23),
            (40, 0),
            (40, 23),
            (0, 12),
            (79, 12),
        ] {
            assert_eq!(second[(x, y)].bg, Color::Rgb(1, 2, 3), "({x}, {y})");
        }
    }

    #[test]
    fn toggling_the_setting_changes_the_layout_area_at_once() {
        let mut app = app_for("plain", false);
        app.set_screen_size(80, 24);
        assert_eq!(app.content_area(), ratatui::layout::Rect::new(0, 0, 80, 24));
        run(&mut app, "edge-margin");
        assert!(app.editor_prefs.edge_margin);
        app.set_screen_size(80, 24);
        assert_eq!(app.content_area(), ratatui::layout::Rect::new(0, 0, 78, 22));
        run(&mut app, "uniform-edge-rows");
        assert!(!app.editor_prefs.edge_margin, "the old name still runs it");
        app.set_screen_size(80, 24);
        assert_eq!(app.content_area(), ratatui::layout::Rect::new(0, 0, 80, 24));
    }
}

#[cfg(test)]
mod edge_margin_sides_tests {
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer as CellBuffer};

    use crate::action::{CommandBarAction, SemanticAction};
    use crate::app::App;
    use crate::buffer::Buffer;
    use crate::ui::EdgeMargins;

    fn margins(top: u16, bottom: u16, left: u16, right: u16) -> EdgeMargins {
        EdgeMargins {
            top,
            bottom,
            left,
            right,
        }
    }

    fn app_with(on: bool, m: EdgeMargins, explorer: bool) -> App {
        let mut app = App::new(Buffer::from_text("one\ntwo\nthree\n"), None);
        app.editor_prefs.edge_margin = on;
        app.editor_prefs.edge_margin_top = m.top;
        app.editor_prefs.edge_margin_bottom = m.bottom;
        app.editor_prefs.edge_margin_left = m.left;
        app.editor_prefs.edge_margin_right = m.right;
        app.explorer.open = explorer;
        app
    }

    fn draw(app: &mut App, width: u16, height: u16) -> CellBuffer {
        app.set_screen_size(width, height);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| super::render(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn run(app: &mut App, command: &str) {
        app.handle(SemanticAction::OpenCommandBar);
        app.handle(SemanticAction::CommandBar(CommandBarAction::Insert(
            command.into(),
        )));
        app.handle(SemanticAction::CommandBar(CommandBarAction::Submit));
    }

    #[test]
    fn asymmetric_margins_fill_each_side_and_offset_the_content() {
        for explorer in [false, true] {
            for m in [
                margins(2, 0, 3, 1),
                margins(0, 3, 0, 2),
                margins(5, 5, 5, 5),
                margins(0, 0, 0, 0),
            ] {
                let (width, height) = (100u16, 30u16);
                let mut app = app_with(true, m, explorer);
                let editor_bg = app.styles().editor_bg;
                let drawn = draw(&mut app, width, height);
                let inner_w = width - m.left - m.right;
                let inner_h = height - m.top - m.bottom;
                assert_eq!(
                    app.content_area(),
                    ratatui::layout::Rect::new(0, 0, inner_w, inner_h),
                    "{m:?}"
                );
                // The ring: every cell outside the inner rectangle is blank editor bg.
                for y in 0..height {
                    for x in 0..width {
                        let inside = x >= m.left
                            && x < m.left + inner_w
                            && y >= m.top
                            && y < m.top + inner_h;
                        if inside {
                            continue;
                        }
                        let cell = &drawn[(x, y)];
                        assert_eq!(cell.symbol(), " ", "{m:?} ({x}, {y})");
                        assert_eq!(cell.bg, editor_bg, "{m:?} ({x}, {y})");
                    }
                }
                // The content is the un-margined screen of the inner size, placed at (left, top).
                let mut plain = app_with(false, EdgeMargins::default(), explorer);
                let inner = draw(&mut plain, inner_w, inner_h);
                for y in 0..inner_h {
                    for x in 0..inner_w {
                        assert_eq!(
                            drawn[(x + m.left, y + m.top)],
                            inner[(x, y)],
                            "{m:?} ({x}, {y})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn off_ignores_the_side_sizes_and_draws_as_before() {
        let mut off = app_with(false, margins(3, 3, 3, 3), true);
        let mut plain = app_with(false, EdgeMargins::default(), true);
        assert_eq!(draw(&mut off, 80, 24), draw(&mut plain, 80, 24));
        assert_eq!(off.content_area(), ratatui::layout::Rect::new(0, 0, 80, 24));
    }

    #[test]
    fn margins_shrink_the_larger_side_until_the_ui_keeps_20_by_8() {
        let prefs = |m: EdgeMargins| app_with(true, m, false).editor_prefs;
        // A screen under 20 by 8 keeps none.
        assert_eq!(
            super::edge_margins(&prefs(margins(1, 1, 1, 1)), 19, 30),
            EdgeMargins::default()
        );
        assert_eq!(
            super::edge_margins(&prefs(margins(1, 1, 1, 1)), 30, 7),
            EdgeMargins::default()
        );
        // Fits: unchanged.
        assert_eq!(
            super::edge_margins(&prefs(margins(2, 3, 4, 5)), 100, 30),
            margins(2, 3, 4, 5)
        );
        // 24 wide, 5 + 5 would leave 14: shrink the larger (right), then they tie and
        // the right gives way, until 2 + 2 = 4 left, 24 - 4 = 20.
        assert_eq!(
            super::edge_margins(&prefs(margins(0, 0, 5, 5)), 24, 30),
            margins(0, 0, 2, 2)
        );
        // Unequal: only the larger side shrinks.
        assert_eq!(
            super::edge_margins(&prefs(margins(0, 0, 1, 5)), 24, 30),
            margins(0, 0, 1, 3)
        );
        // Vertical: 10 rows, 5 + 5 would leave 0: shrink to 1 + 1.
        assert_eq!(
            super::edge_margins(&prefs(margins(5, 5, 0, 0)), 40, 10),
            margins(1, 1, 0, 0)
        );
        // A side above 5 in the file is capped at 5.
        assert_eq!(
            super::edge_margins(&prefs(margins(9, 0, 0, 0)), 100, 30),
            margins(5, 0, 0, 0)
        );
    }

    #[test]
    fn edge_margin_size_command_sets_shows_and_rejects() {
        let mut app = app_with(true, margins(1, 1, 1, 1), false);
        run(&mut app, "edge-margin-size 2 0 3 1");
        let p = &app.editor_prefs;
        assert_eq!(
            margins(
                p.edge_margin_top,
                p.edge_margin_bottom,
                p.edge_margin_left,
                p.edge_margin_right
            ),
            margins(2, 0, 3, 1)
        );
        assert_eq!(
            app.message.as_deref(),
            Some("Edge margin on (top 2 bottom 0 left 3 right 1)")
        );
        // No argument: shows the sizes, changes nothing.
        run(&mut app, "edge-margin-size");
        assert_eq!(
            app.message.as_deref(),
            Some("Edge margin on (top 2 bottom 0 left 3 right 1)")
        );
        for bad in [
            "edge-margin-size 1 2 3",
            "edge-margin-size 1 2 3 4 5",
            "edge-margin-size 6 0 0 0",
            "edge-margin-size a 0 0 0",
            "edge-margin-size -1 0 0 0",
        ] {
            run(&mut app, bad);
            let message = app.message.clone().unwrap_or_default();
            assert!(
                message.starts_with("Usage: edge-margin-size")
                    || message.starts_with("Invalid edge margin size"),
                "{bad}: {message}"
            );
            let p = &app.editor_prefs;
            assert_eq!(
                margins(
                    p.edge_margin_top,
                    p.edge_margin_bottom,
                    p.edge_margin_left,
                    p.edge_margin_right
                ),
                margins(2, 0, 3, 1),
                "{bad} changes nothing"
            );
        }
    }
}
