//! Terminal User Interface for mq-db using ratatui + crossterm.

use std::io;

use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};

use crate::{
    DocumentStore, MqdbError, SqlEngine,
    block::{Block as DocBlock, BlockType},
    document::Document,
    sql::{QueryOutput, Value, table_rule},
};

// Theme: mirrors the navy and orange palette of docs/index.html
mod theme {
    use ratatui::style::Color;

    pub const PAPER: Color = Color::Rgb(13, 18, 32);
    pub const PAPER_ALT: Color = Color::Rgb(20, 27, 45);
    pub const RAISED: Color = Color::Rgb(26, 35, 56);
    pub const NUM: Color = Color::Rgb(125, 211, 252);
    pub const PAPER_DEEP: Color = Color::Rgb(39, 49, 74);
    pub const INK: Color = Color::Rgb(244, 244, 245);
    pub const INK_DIM: Color = Color::Rgb(165, 173, 194);
    pub const ACCENT: Color = Color::Rgb(249, 115, 22);
    pub const ACCENT_DIM: Color = Color::Rgb(58, 32, 14);
    pub const MARK: Color = Color::Rgb(134, 214, 170);
    pub const ERROR: Color = Color::Rgb(224, 90, 90);
    pub const SAGE: Color = Color::Rgb(150, 168, 111);
    pub const LAVENDER: Color = Color::Rgb(163, 140, 173);
    pub const TEAL: Color = Color::Rgb(122, 170, 163);
    pub const DUSK: Color = Color::Rgb(140, 150, 191);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryMode {
    Sql,
    Find,
}

impl QueryMode {
    fn label(self) -> &'static str {
        match self {
            QueryMode::Sql => "SQL",
            QueryMode::Find => "find",
        }
    }

    fn toggle(self) -> Self {
        match self {
            QueryMode::Sql => QueryMode::Find,
            QueryMode::Find => QueryMode::Sql,
        }
    }
}

// A results-pane line; multiple spans let `find` highlight matches mid-line.
#[derive(Clone)]
struct ResultLine {
    spans: Vec<(String, Style)>,
}

impl ResultLine {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            spans: vec![(text.into(), Style::default())],
        }
    }

    fn styled(text: impl Into<String>, style: Style) -> Self {
        Self {
            spans: vec![(text.into(), style)],
        }
    }

    fn spans(spans: Vec<(String, Style)>) -> Self {
        Self { spans }
    }
}

/// Splits `text` into spans, styling `ranges` (sorted, non-overlapping char
/// offsets from [`crate::search::snippet`]) as `highlight`, rest as `base`.
fn highlighted_spans(
    text: &str,
    ranges: &[(usize, usize)],
    base: Style,
    highlight: Style,
) -> Vec<(String, Style)> {
    if ranges.is_empty() {
        return vec![(text.to_string(), base)];
    }

    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    let mut i = 0;

    for &(s, e) in ranges {
        let s = s.min(chars.len());
        let e = e.min(chars.len());

        if s > i {
            spans.push((chars[i..s].iter().collect::<String>(), base));
        }

        if e > s {
            spans.push((chars[s..e].iter().collect::<String>(), highlight));
        }

        i = i.max(e);
    }

    if i < chars.len() {
        spans.push((chars[i..].iter().collect::<String>(), base));
    }

    spans
}

// Lines above the first data row of a table; they stay put while scrolling.
const TABLE_HEADER: usize = 3;

fn table_lines(out: &QueryOutput) -> Vec<ResultLine> {
    let dim = Style::default().fg(theme::INK_DIM);

    if out.columns.is_empty() || out.rows.is_empty() {
        return vec![ResultLine::styled(out.to_table().trim_end(), dim)];
    }

    let table = out.table_cells(true);
    let line = Style::default().fg(theme::PAPER_DEEP);
    let row = |cells: &[String], style: &dyn Fn(usize) -> Style| {
        let mut spans = vec![("│".to_string(), line)];

        for (i, cell) in cells.iter().enumerate() {
            spans.push((format!(" {cell} "), style(i)));
            spans.push(("│".to_string(), line));
        }

        ResultLine::spans(spans)
    };
    let rule = |l, m, r| ResultLine::styled(table_rule(&table.widths, l, m, r), line);

    let mut lines = vec![
        rule('┌', '┬', '┐'),
        row(&table.header, &|_| dim.bg(theme::RAISED)),
        rule('├', '┼', '┤'),
    ];

    for (cells, values) in table.rows.iter().zip(&out.rows) {
        lines.push(row(cells, &|i| match values.get(i) {
            Some(Value::Int(_) | Value::Float(_)) => Style::default().fg(theme::NUM),
            Some(Value::Null) => dim,
            _ => Style::default().fg(theme::INK),
        }));
    }

    lines.push(rule('└', '┴', '┘'));
    lines
}

struct App {
    store: DocumentStore,
    mode: QueryMode,
    input: String,
    cursor_pos: usize,
    result_lines: Vec<ResultLine>,
    doc_list_state: ListState,
    // (file name, meta line) per document; the store doesn't change.
    doc_labels: Vec<(String, String)>,
    doc_offset: usize,
    // Document shown instead of `result_lines`; only visible rows are built.
    detail_doc: Option<usize>,
    input_focused: bool,
    result_scroll: usize,
    hscroll: usize,
    // Leading `result_lines` that don't scroll vertically.
    pinned: usize,
    // Prose wraps; tables and the block listing pan sideways instead.
    wrap: bool,
    status_msg: Option<String>,
}

impl App {
    fn new(store: DocumentStore) -> Self {
        let mut doc_list_state = ListState::default();

        if !store.documents().is_empty() {
            doc_list_state.select(Some(0));
        }

        let doc_labels = store
            .documents()
            .iter()
            .map(|doc| {
                let filename = doc
                    .path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| format!("doc {}", doc.id));
                let title = doc.zone_maps.title.as_deref().unwrap_or("");
                let meta = if title.is_empty() {
                    format!("  {} blocks", doc.blocks.len())
                } else {
                    format!(
                        "  {} blocks  {}",
                        doc.blocks.len(),
                        title.chars().take(18).collect::<String>()
                    )
                };
                (filename, meta)
            })
            .collect();
        Self {
            store,
            doc_labels,
            doc_offset: 0,
            detail_doc: None,
            mode: QueryMode::Sql,
            input: String::new(),
            cursor_pos: 0,
            result_lines: Vec::new(),
            doc_list_state,
            input_focused: false,
            result_scroll: 0,
            hscroll: 0,
            pinned: 0,
            wrap: false,
            status_msg: None,
        }
    }

    fn run_query(&mut self) {
        let code = self.input.trim().to_string();

        if code.is_empty() {
            return;
        }

        self.result_scroll = 0;
        self.hscroll = 0;
        self.pinned = 0;
        self.wrap = true;
        self.status_msg = None;
        self.detail_doc = None;

        match self.mode {
            QueryMode::Sql => match SqlEngine::new(&self.store) {
                Ok(engine) => match engine.execute(&code) {
                    Ok(out) => {
                        self.result_lines = table_lines(&out);
                        self.pinned = if out.rows.is_empty() { 0 } else { TABLE_HEADER };
                        self.wrap = false;
                        self.status_msg = Some(format!(
                            "{} row{}",
                            out.rows.len(),
                            if out.rows.len() == 1 { "" } else { "s" }
                        ));
                    }
                    Err(e) => {
                        self.result_lines = vec![ResultLine::styled(
                            format!("error: {}", e),
                            Style::default().fg(theme::ERROR),
                        )];
                    }
                },
                Err(e) => {
                    self.result_lines = vec![ResultLine::styled(
                        format!("engine error: {}", e),
                        Style::default().fg(theme::ERROR),
                    )];
                }
            },
            QueryMode::Find => match crate::search::find_hits(&self.store, &code, 50) {
                Ok(hits) => {
                    if hits.is_empty() {
                        self.result_lines = vec![ResultLine::styled(
                            "(no matches)".to_string(),
                            Style::default().fg(theme::INK_DIM),
                        )];
                    } else {
                        let mut lines = Vec::new();

                        for hit in &hits {
                            let (icon, color) = find_hit_style(&hit.block_type);
                            lines.push(ResultLine::spans(vec![
                                (format!("{icon} "), Style::default().fg(color)),
                                (
                                    hit.path.clone(),
                                    Style::default()
                                        .fg(theme::ACCENT)
                                        .add_modifier(Modifier::BOLD),
                                ),
                                (
                                    format!("  {:.2}", hit.score),
                                    Style::default().fg(theme::INK_DIM),
                                ),
                            ]));
                            let (snippet, ranges) = crate::search::snippet(&hit.content, &code, 90);
                            lines.push(ResultLine::spans(highlighted_spans(
                                &snippet,
                                &ranges,
                                Style::default().fg(theme::INK),
                                Style::default()
                                    .fg(theme::PAPER)
                                    .bg(theme::MARK)
                                    .add_modifier(Modifier::BOLD),
                            )));
                            lines.push(ResultLine::plain(String::new()));
                        }

                        self.status_msg = Some(format!(
                            "{} match{}",
                            hits.len(),
                            if hits.len() == 1 { "" } else { "es" }
                        ));
                        self.result_lines = lines;
                    }
                }
                Err(e) => {
                    self.result_lines = vec![ResultLine::styled(
                        format!("error: {}", e),
                        Style::default().fg(theme::ERROR),
                    )];
                }
            },
        }
    }

    fn show_selected_document(&mut self) {
        let Some(idx) = self.doc_list_state.selected() else {
            return;
        };
        if idx >= self.store.documents().len() {
            return;
        }

        self.detail_doc = Some(idx);
        self.result_scroll = 0;
        self.hscroll = 0;
        self.pinned = 0;
        self.wrap = false;
        self.status_msg = None;
    }

    fn result_len(&self) -> usize {
        match self.detail_doc.and_then(|i| self.store.documents().get(i)) {
            Some(doc) => detail_header(doc).len() + doc.blocks.len(),
            None => self.result_lines.len() - self.pinned,
        }
    }

    // The `take` lines starting at the current scroll position.
    fn result_window(&self, take: usize) -> Vec<ResultLine> {
        let skip = self.result_scroll;
        let Some(doc) = self.detail_doc.and_then(|i| self.store.documents().get(i)) else {
            let (header, body) = self.result_lines.split_at(self.pinned);
            return header
                .iter()
                .chain(body.iter().skip(skip))
                .take(take)
                .cloned()
                .collect();
        };
        let mut lines = detail_header(doc);
        let header = lines.len();
        lines.drain(..skip.min(header));
        lines.truncate(take);
        let from = skip.saturating_sub(header);
        let room = take - lines.len();
        lines.extend(doc.blocks.iter().skip(from).take(room).map(detail_row));
        lines
    }

    fn doc_count(&self) -> usize {
        self.store.documents().len()
    }

    fn select_next(&mut self) {
        let count = self.doc_count();

        if count == 0 {
            return;
        }

        let i = self
            .doc_list_state
            .selected()
            .map_or(0, |i| (i + 1).min(count - 1));
        self.doc_list_state.select(Some(i));
        self.show_selected_document();
    }

    fn select_prev(&mut self) {
        let count = self.doc_count();

        if count == 0 {
            return;
        }

        let i = self
            .doc_list_state
            .selected()
            .map_or(0, |i| i.saturating_sub(1));
        self.doc_list_state.select(Some(i));
        self.show_selected_document();
    }

    fn insert_char(&mut self, c: char) {
        let byte_pos = self
            .input
            .char_indices()
            .nth(self.cursor_pos)
            .map_or(self.input.len(), |(i, _)| i);
        self.input.insert(byte_pos, c);
        self.cursor_pos += 1;
    }

    fn delete_char_before(&mut self) {
        if self.cursor_pos == 0 {
            return;
        }

        self.cursor_pos -= 1;
        let byte_pos = self
            .input
            .char_indices()
            .nth(self.cursor_pos)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len());
        self.input.remove(byte_pos);
    }

    fn move_cursor_left(&mut self) {
        self.cursor_pos = self.cursor_pos.saturating_sub(1);
    }

    fn move_cursor_right(&mut self) {
        if self.cursor_pos < self.input.chars().count() {
            self.cursor_pos += 1;
        }
    }
}

fn detail_header(doc: &Document) -> Vec<ResultLine> {
    let path = doc
        .path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| format!("<inline doc {}>", doc.id));
    let mut lines = vec![ResultLine::styled(
        path,
        Style::default()
            .fg(theme::ACCENT)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(title) = &doc.zone_maps.title {
        lines.push(ResultLine::styled(
            format!("  title   {}", title),
            Style::default().fg(theme::INK),
        ));
    }

    lines.push(ResultLine::styled(
        format!("  blocks  {}", doc.blocks.len()),
        Style::default().fg(theme::INK_DIM),
    ));
    if !doc.zone_maps.tags.is_empty() {
        lines.push(ResultLine::styled(
            format!("  tags    {}", doc.zone_maps.tags.join(", ")),
            Style::default().fg(theme::MARK),
        ));
    }

    lines.push(ResultLine::plain(String::new()));
    lines.push(ResultLine::styled(
        format!("  {:<4}  {:<4}  {:<14}  content", "pre", "post", "type"),
        Style::default().fg(theme::INK_DIM),
    ));
    lines.push(ResultLine::styled(
        format!(
            "  {}  {}  {}  {}",
            "────",
            "────",
            "──────────────",
            "─".repeat(40)
        ),
        Style::default().fg(theme::PAPER_DEEP),
    ));
    lines
}

fn detail_row(block: &DocBlock) -> ResultLine {
    let (icon, type_label, color) = block_display(&block.block_type, block.heading_depth());
    let depth = block.heading_depth().unwrap_or(0) as usize;
    let indent = "  ".repeat(depth.saturating_sub(1));
    let mut preview: String = block.content.chars().take(48).collect();

    if block.content.chars().nth(48).is_some() {
        preview.push('…');
    }

    let preview = preview.replace('\n', " ");
    ResultLine::styled(
        format!(
            "  {:>4}  {:>4}  {:<2} {:<12}  {}{}",
            block.pre, block.post, icon, type_label, indent, preview,
        ),
        Style::default().fg(color),
    )
}

fn block_display(bt: &BlockType, depth: Option<u8>) -> (&'static str, String, Color) {
    match bt {
        BlockType::Heading => {
            let icon = "#";
            let label = format!("H{}", depth.unwrap_or(1));
            (icon, label, theme::ACCENT)
        }
        BlockType::Paragraph => ("¶", "paragraph".to_string(), theme::INK),
        BlockType::Code => ("{}", "code".to_string(), theme::MARK),
        BlockType::List => ("•", "list".to_string(), theme::SAGE),
        BlockType::Blockquote => ("❝", "blockquote".to_string(), theme::LAVENDER),
        BlockType::TableCell | BlockType::TableRow | BlockType::TableAlign => {
            ("▦", "table".to_string(), theme::TEAL)
        }
        BlockType::Yaml | BlockType::Toml => ("≡", "frontmatter".to_string(), theme::INK_DIM),
        BlockType::Html => ("<>", "html".to_string(), theme::INK_DIM),
        BlockType::HorizontalRule => ("─", "hr".to_string(), theme::PAPER_DEEP),
        BlockType::Math => ("∑", "math".to_string(), theme::DUSK),
        BlockType::Definition => ("§", "definition".to_string(), theme::INK_DIM),
        BlockType::Footnote => ("†", "footnote".to_string(), theme::INK_DIM),
    }
}

/// Like [`block_display`] but keyed by string, since `find` hits come from
/// a SQL row rather than a typed [`BlockType`].
fn find_hit_style(block_type: &str) -> (&'static str, Color) {
    match block_type {
        "heading" => ("#", theme::ACCENT),
        "paragraph" => ("¶", theme::INK),
        "code" => ("{}", theme::MARK),
        "list" => ("•", theme::SAGE),
        "blockquote" => ("❝", theme::LAVENDER),
        "table_cell" | "table_row" | "table_align" => ("▦", theme::TEAL),
        "yaml" | "toml" => ("≡", theme::INK_DIM),
        "html" => ("<>", theme::INK_DIM),
        "horizontal_rule" => ("─", theme::PAPER_DEEP),
        "math" => ("∑", theme::DUSK),
        "definition" => ("§", theme::INK_DIM),
        "footnote" => ("†", theme::INK_DIM),
        _ => ("?", theme::INK_DIM),
    }
}

/// Launch the TUI. Blocks until the user quits.
pub fn run(store: DocumentStore) -> Result<(), MqdbError> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(store);
    app.show_selected_document();

    let mut dirty = true;
    'main: loop {
        if dirty {
            terminal.draw(|f| ui(f, &mut app))?;
            dirty = false;
        }

        if !event::poll(std::time::Duration::from_millis(500))? {
            continue;
        }

        // Handle everything already queued before the next draw, so key repeat
        // cannot build a backlog of frames.
        loop {
            match event::read()? {
                Event::Key(key) if is_key_press(&key) => {
                    if handle_key(&mut app, key) {
                        break 'main;
                    }

                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }

            if !event::poll(std::time::Duration::ZERO)? {
                break;
            }
        }
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    Ok(())
}

/// Windows reports both press and release per keystroke; only handle press.
fn is_key_press(key: &KeyEvent) -> bool {
    key.kind == KeyEventKind::Press
}

/// Returns `true` if the app should quit.
fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
        return true;
    }

    if app.input_focused {
        match key.code {
            KeyCode::Esc => app.input_focused = false,
            KeyCode::Enter => app.run_query(),
            KeyCode::Backspace => app.delete_char_before(),
            KeyCode::Left => app.move_cursor_left(),
            KeyCode::Right => app.move_cursor_right(),
            KeyCode::Home => app.cursor_pos = 0,
            KeyCode::End => app.cursor_pos = app.input.chars().count(),
            KeyCode::Tab => app.mode = app.mode.toggle(),
            KeyCode::Char(c) => app.insert_char(c),
            _ => {}
        }
    } else {
        match key.code {
            KeyCode::Char('q') => return true,
            KeyCode::Char('i') => app.input_focused = true,
            KeyCode::Tab => app.mode = app.mode.toggle(),
            KeyCode::Char('j') | KeyCode::Down => app.select_next(),
            KeyCode::Char('k') | KeyCode::Up => app.select_prev(),
            KeyCode::Char('h') | KeyCode::Left => app.hscroll = app.hscroll.saturating_sub(8),
            KeyCode::Char('l') | KeyCode::Right => app.hscroll += 8,
            KeyCode::Char('g') => {
                app.result_scroll = 0;
            }
            KeyCode::Char('G') => {
                app.result_scroll = app.result_len().saturating_sub(1);
            }
            KeyCode::PageDown | KeyCode::Char('d') => {
                app.result_scroll =
                    (app.result_scroll + 10).min(app.result_len().saturating_sub(1));
            }
            KeyCode::PageUp | KeyCode::Char('u') => {
                app.result_scroll = app.result_scroll.saturating_sub(10);
            }
            _ => {}
        }
    }
    false
}

fn ui(f: &mut Frame, app: &mut App) {
    let area = f.area();

    f.render_widget(
        Block::default().style(Style::default().bg(theme::PAPER).fg(theme::INK)),
        area,
    );

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);

    render_title_bar(f, app, vertical[0]);

    let main = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(28), Constraint::Percentage(72)])
        .split(vertical[1]);

    render_doc_list(f, app, main[0]);

    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(main[1]);

    render_input(f, app, right[0]);
    render_results(f, app, right[1]);

    render_status_bar(f, app, vertical[2]);
}

fn render_title_bar(f: &mut Frame, app: &App, area: Rect) {
    let help = if app.input_focused {
        "Tab:switch  Enter:run  Esc:blur  Ctrl+C:quit"
    } else {
        "Tab:switch  i:input  j/k:nav  d/u:scroll  h/l:pan  q:quit"
    };
    let accent = Style::default()
        .fg(theme::ACCENT)
        .add_modifier(Modifier::BOLD);
    let line = Line::from(vec![
        Span::styled(" mq-db  ", accent),
        Span::styled(
            format!("{}  ", app.mode.label()),
            Style::default().fg(theme::MARK),
        ),
        Span::styled(help, Style::default().fg(theme::INK_DIM)),
    ]);
    f.render_widget(
        Paragraph::new(line).style(Style::default().bg(theme::PAPER_ALT)),
        area,
    );
}

fn render_status_bar(f: &mut Frame, app: &App, area: Rect) {
    let msg = app.status_msg.as_deref().unwrap_or("");
    let total = format!(
        " {} doc{}  {} block{}  {}",
        app.store.len(),
        if app.store.len() == 1 { "" } else { "s" },
        app.store
            .documents()
            .iter()
            .map(|d| d.blocks.len())
            .sum::<usize>(),
        if app
            .store
            .documents()
            .iter()
            .map(|d| d.blocks.len())
            .sum::<usize>()
            == 1
        {
            ""
        } else {
            "s"
        },
        msg,
    );
    f.render_widget(
        Paragraph::new(total).style(Style::default().bg(theme::PAPER_ALT).fg(theme::INK_DIM)),
        area,
    );
}

fn render_doc_list(f: &mut Frame, app: &mut App, area: Rect) {
    // Each entry is two lines tall inside a one-cell border.
    let visible = (area.height.saturating_sub(2) / 2).max(1) as usize;
    let selected = app.doc_list_state.selected().unwrap_or(0);

    if selected < app.doc_offset {
        app.doc_offset = selected;
    } else if selected >= app.doc_offset + visible {
        app.doc_offset = selected + 1 - visible;
    }
    let end = (app.doc_offset + visible).min(app.doc_labels.len());
    let items: Vec<ListItem> = app.doc_labels[app.doc_offset..end]
        .iter()
        .map(|(filename, meta)| {
            ListItem::new(vec![
                Line::from(Span::styled(
                    filename.clone(),
                    Style::default().fg(theme::INK).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    meta.clone(),
                    Style::default().fg(theme::INK_DIM),
                )),
            ])
        })
        .collect();
    let mut window_state = ListState::default();
    window_state.select(app.doc_list_state.selected().map(|i| i - app.doc_offset));

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme::PAPER_DEEP))
                .title(Span::styled(
                    " Documents ",
                    Style::default()
                        .fg(theme::ACCENT)
                        .add_modifier(Modifier::BOLD),
                )),
        )
        .highlight_style(
            Style::default()
                .bg(theme::ACCENT_DIM)
                .fg(theme::INK)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    f.render_stateful_widget(list, area, &mut window_state);
}

fn render_input(f: &mut Frame, app: &App, area: Rect) {
    let border_style = if app.input_focused {
        Style::default().fg(theme::MARK)
    } else {
        Style::default().fg(theme::PAPER_DEEP)
    };
    let title_style = if app.input_focused {
        Style::default()
            .fg(theme::MARK)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::INK_DIM)
    };
    let title = format!(" {} ", app.mode.label());

    let before_cursor: String = app.input.chars().take(app.cursor_pos).collect();
    let at_cursor: String = app
        .input
        .chars()
        .nth(app.cursor_pos)
        .map_or(" ".to_string(), |c| c.to_string());
    let after_cursor: String = app.input.chars().skip(app.cursor_pos + 1).collect();

    let spans = if app.input_focused {
        vec![
            Span::raw(before_cursor),
            Span::styled(at_cursor, Style::default().bg(theme::MARK).fg(theme::PAPER)),
            Span::raw(after_cursor),
        ]
    } else {
        vec![Span::styled(
            app.input.clone(),
            Style::default().fg(theme::INK_DIM),
        )]
    };

    // One row that pans to keep the cursor in view; columns, not chars, as CJK is two wide.
    let inner = area.width.saturating_sub(2) as usize;
    let cursor = Line::from(app.input.chars().take(app.cursor_pos).collect::<String>()).width();
    let cursor_width = Line::from(
        app.input
            .chars()
            .nth(app.cursor_pos)
            .map_or(" ".to_string(), String::from),
    )
    .width();
    let scroll = if app.input_focused {
        (cursor + cursor_width).saturating_sub(inner)
    } else {
        0
    };

    let widget = Paragraph::new(Line::from(spans))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(title, title_style))
                .border_style(border_style),
        )
        .scroll((0, scroll.min(u16::MAX as usize) as u16));
    f.render_widget(widget, area);

    if app.input_focused {
        let x = cursor.saturating_sub(scroll).min(inner) as u16;
        f.set_cursor_position((area.x + 1 + x, area.y + 1));
    }
}

fn render_results(f: &mut Frame, app: &mut App, area: Rect) {
    // Build only the lines that can be on screen.
    let lines: Vec<Line> = app
        .result_window(area.height as usize)
        .iter()
        .map(|rl| {
            Line::from(
                rl.spans
                    .iter()
                    .map(|(text, style)| Span::styled(text.clone(), *style))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();

    let inner = area.width.saturating_sub(2) as usize;
    let widest = lines.iter().map(Line::width).max().unwrap_or(0);
    app.hscroll = if app.wrap {
        0
    } else {
        app.hscroll.min(widest.saturating_sub(inner))
    };
    let title = if !app.wrap && widest > inner {
        " Results  ◀ h/l ▶ "
    } else {
        " Results "
    };

    let mut widget = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme::PAPER_DEEP))
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(theme::ACCENT)
                        .add_modifier(Modifier::BOLD),
                )),
        )
        .scroll((0, app.hscroll.min(u16::MAX as usize) as u16));

    if app.wrap {
        widget = widget.wrap(Wrap { trim: false });
    }

    f.render_widget(widget, area);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press)
    }

    fn release(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release)
    }

    #[test]
    fn is_key_press_accepts_press_only() {
        assert!(is_key_press(&press(KeyCode::Char('i'))));
        assert!(!is_key_press(&release(KeyCode::Char('i'))));
        assert!(!is_key_press(&KeyEvent::new_with_kind(
            KeyCode::Char('i'),
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        )));
    }

    /// Regression test for the Windows double-input bug.
    #[test]
    fn windows_style_press_and_release_pair_inserts_char_once() {
        let mut app = App::new(DocumentStore::default());
        app.input_focused = true;

        for key in [press(KeyCode::Char('j')), release(KeyCode::Char('j'))] {
            if is_key_press(&key) {
                handle_key(&mut app, key);
            }
        }

        assert_eq!(app.input, "j");
    }

    #[test]
    fn windows_style_press_and_release_pair_toggles_mode_once() {
        let mut app = App::new(DocumentStore::default());
        app.input_focused = true;

        for key in [press(KeyCode::Tab), release(KeyCode::Tab)] {
            if is_key_press(&key) {
                handle_key(&mut app, key);
            }
        }

        assert_eq!(app.mode, QueryMode::Find);
    }

    #[test]
    fn toggle_cycles_through_both_modes() {
        assert_eq!(QueryMode::Sql.toggle(), QueryMode::Find);
        assert_eq!(QueryMode::Find.toggle(), QueryMode::Sql);
    }

    #[test]
    fn find_mode_highlights_the_matched_term() {
        let mut store = DocumentStore::default();
        store
            .add_str("# Title\n\nSome text about error handling.\n")
            .unwrap();

        let mut app = App::new(store);
        app.mode = QueryMode::Find;
        app.input = "error".to_string();
        app.run_query();

        let highlighted = app.result_lines.iter().any(|rl| {
            rl.spans
                .iter()
                .any(|(text, style)| text == "error" && style.bg == Some(theme::MARK))
        });
        assert!(
            highlighted,
            "expected a highlighted 'error' span in results"
        );
    }

    fn store_with_docs(n: usize, sections: usize) -> DocumentStore {
        let mut store = DocumentStore::default();
        for d in 0..n {
            let mut md = format!("# Doc {d}\n\n");
            for j in 0..sections {
                md.push_str(&format!("## Section {j}\n\nParagraph {j} of doc {d}.\n\n"));
            }
            store.add_str(&md).unwrap();
        }
        store
    }

    fn text(lines: &[ResultLine]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|(t, _)| t.as_str()).collect())
            .collect()
    }

    #[test]
    fn detail_window_matches_the_full_listing_at_any_scroll() {
        let mut app = App::new(store_with_docs(1, 6));
        app.show_selected_document();
        let doc = &app.store.documents()[0];
        let mut full = detail_header(doc);
        full.extend(doc.blocks.iter().map(detail_row));
        let full = text(&full);
        assert_eq!(app.result_len(), full.len());

        for scroll in 0..full.len() + 2 {
            for take in [1, 5, 12, 100] {
                app.result_scroll = scroll;
                let expected: Vec<String> = full.iter().skip(scroll).take(take).cloned().collect();
                assert_eq!(
                    text(&app.result_window(take)),
                    expected,
                    "scroll {scroll}, take {take}"
                );
            }
        }
    }

    #[test]
    fn selecting_another_document_shows_it_and_resets_the_scroll() {
        let mut app = App::new(store_with_docs(3, 4));
        app.show_selected_document();
        app.result_scroll = 5;
        app.select_next();
        assert_eq!(app.detail_doc, Some(1));
        assert_eq!(app.result_scroll, 0);
        app.select_prev();
        app.select_prev();
        assert_eq!(
            app.detail_doc,
            Some(0),
            "selection stops at the first document"
        );
    }

    #[test]
    fn running_a_query_replaces_the_detail_view() {
        let mut app = App::new(store_with_docs(2, 2));
        app.show_selected_document();
        app.input = "SELECT count(*) AS n FROM documents".to_string();
        app.run_query();
        assert_eq!(app.detail_doc, None);
        assert!(text(&app.result_window(10)).iter().any(|l| l.contains('n')));
    }

    #[test]
    fn scroll_keys_stay_inside_the_result() {
        let mut app = App::new(store_with_docs(1, 3));
        app.show_selected_document();
        let last = app.result_len() - 1;
        handle_key(&mut app, press(KeyCode::Char('G')));
        assert_eq!(app.result_scroll, last);
        handle_key(&mut app, press(KeyCode::PageDown));
        assert_eq!(app.result_scroll, last, "page down must not pass the end");
        handle_key(&mut app, press(KeyCode::Char('g')));
        handle_key(&mut app, press(KeyCode::PageUp));
        assert_eq!(app.result_scroll, 0);
    }

    #[test]
    fn wide_table_pans_without_wrapping_and_keeps_its_header() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = App::new(store_with_docs(1, 8));
        app.input = "SELECT content, content, content, content FROM blocks".to_string();
        app.run_query();
        let mut terminal = Terminal::new(TestBackend::new(60, 14)).unwrap();
        let mut screen = |app: &mut App| {
            terminal.draw(|f| ui(f, app)).unwrap();
            let buffer = terminal.backend().buffer();
            buffer
                .content
                .chunks(buffer.area.width as usize)
                .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };

        let before = screen(&mut app);
        assert!(before[5].contains('┌') && before[6].contains("content"));

        handle_key(&mut app, press(KeyCode::Char('l')));
        handle_key(&mut app, press(KeyCode::PageDown));
        let after = screen(&mut app);
        assert_eq!(app.hscroll, 8);
        assert!(after[6].contains("content"), "header stays while scrolling");
        assert_ne!(before[6], after[6], "header pans with the columns");
    }

    #[test]
    fn input_cursor_follows_wide_and_long_text() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = App::new(DocumentStore::default());
        app.input_focused = true;
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let mut cursor_after = |app: &mut App, c: char, n: usize| {
            for _ in 0..n {
                app.insert_char(c);
            }
            terminal.draw(|f| ui(f, app)).unwrap();
            terminal.get_cursor_position().unwrap()
        };

        let start = cursor_after(&mut app, 'a', 0);
        let wide = cursor_after(&mut app, '検', 3);
        assert_eq!(wide.x, start.x + 6);
        let long = cursor_after(&mut app, 'a', 100);
        assert_eq!((long.x, long.y), (58, start.y), "stays inside the box");
    }

    #[test]
    fn document_list_scrolls_to_keep_the_selection_visible() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = App::new(store_with_docs(30, 1));
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        assert_eq!(app.doc_offset, 0);

        for _ in 0..10 {
            app.select_next();
        }
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        let selected = app.doc_list_state.selected().unwrap();
        assert!(app.doc_offset <= selected && selected < app.doc_offset + 4);

        for _ in 0..10 {
            app.select_prev();
        }
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        assert_eq!(app.doc_offset, 0);
    }
}
