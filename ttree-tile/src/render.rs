//! The compositor.
//!
//! ratatui's `Layout` is flat rows and columns and cannot express i3-style
//! nesting, so the tree walk here is custom: splits hand each child a rect by
//! weight and recurse, while tabbed and stacked containers draw a header and
//! then give the whole body to the one visible child. Each leaf blits its VT
//! parser's screen through tui-term.
//!
//! Chrome colors come from `ttree-core`'s theme, which reads the user's own
//! tmux status-bar styling, so a tiled screen matches the rest of ttree and the
//! terminal it is running in.

use ratatui::{
    layout::{Constraint, Layout as RLayout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};
use slotmap::SecondaryMap;
use ttree_core::theme::Theme;

use crate::engine::Status;
use crate::fx::Animations;
use crate::hit::{self, Drag, Zone};
use crate::keymap::{self, Mode};
use crate::sidebar::{self, RowKind, View};
use crate::terms::Terms;
use crate::tree::{self, content_rect, Band, Guide, Layout, NodeId, Tree, MIN_LEAF};

/// A modal text prompt (importing a window, renaming a pane).
pub struct Prompt {
    pub title: String,
    pub input: String,
    pub hint: String,
}

/// What the renderer needs to draw the left pane.
pub struct SidebarCtx<'a> {
    pub prefs: &'a sidebar::Prefs,
    pub rows: &'a [sidebar::Row],
    /// Index into `rows` of the highlighted row.
    pub selected: Option<usize>,
    /// First row drawn, so the highlight stays on screen in a long tree.
    pub offset: usize,
    /// The filter narrowing the rows, if one is on.
    pub filter: Option<&'a str>,
    /// Keys are still going into the filter.
    pub filter_typing: bool,
}

/// The sidebar's title row: the view's name, or the filter while one is on.
///
/// The filter sits where the title was rather than in the bar, so it is right
/// above the rows it is narrowing, and an applied one says how to take it off:
/// otherwise rows that are missing look like rows that are gone.
pub fn sidebar_title(view: View, filter: Option<&str>, typing: bool) -> String {
    match filter {
        Some(query) if typing => format!(" /{query}█"),
        Some(query) => format!(" /{query}  Esc clears"),
        None => match view {
            View::Workspace => " Workspace ",
            View::Sessions => " Sessions ",
            View::Snapshots => " Snapshots ",
            View::Workspaces => " Workspaces ",
        }
        .to_string(),
    }
}

pub struct RenderCtx<'a> {
    pub tree: &'a Tree,
    pub rects: &'a SecondaryMap<NodeId, Rect>,
    pub terms: &'a Terms,
    pub theme: &'a Theme,
    pub status: &'a Status,
    pub mode: Mode,
    pub drag: Option<Drag>,
    pub message: Option<&'a str>,
    pub show_help: bool,
    pub prompt: Option<&'a Prompt>,
    /// How many other ttree-tile instances are watching this workspace.
    pub followers: usize,
    pub session: &'a str,
    pub sidebar: SidebarCtx<'a>,
    /// The tmux prefix as the user would write it (`C-b`), for the hints.
    pub prefix_label: &'a str,
    /// A yes/no question in progress, such as confirming a close.
    pub confirm: Option<&'a str>,
    /// Text selected in a pane, highlighted over its cells.
    pub selection: Option<crate::copy::Selection>,
}

/// Where everything goes on screen.
///
/// The one place the sidebar's width is turned into rects: the renderer draws
/// with it, the engine sizes tmux windows from `body`, and the mouse
/// hit-tests against the same numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Areas {
    /// The left pane including its divider column, when shown.
    pub sidebar: Option<Rect>,
    /// What the container tree is laid out in.
    pub body: Rect,
    pub bar: Rect,
}

pub fn areas(full: Rect, prefs: &sidebar::Prefs) -> Areas {
    let rows = RLayout::vertical([Constraint::Fill(1), Constraint::Length(1)]).split(full);
    let (main, bar) = (rows[0], rows[1]);
    // Below a sensible width the panes need every column, so the sidebar
    // steps aside rather than leaving a sliver of each.
    if !prefs.visible || main.width < sidebar::MIN_WIDTH + 20 {
        return Areas { sidebar: None, body: main, bar };
    }
    let width = prefs.clamped_width(main.width);
    Areas {
        sidebar: Some(Rect::new(main.x, main.y, width, main.height)),
        body: Rect::new(main.x + width, main.y, main.width - width, main.height),
        bar,
    }
}

/// The area the tree is laid out in: everything except the sidebar and bar.
pub fn body_area(full: Rect, prefs: &sidebar::Prefs) -> Rect {
    areas(full, prefs).body
}

/// The sidebar's rows, below its title and left of its divider.
pub fn sidebar_rows_area(sidebar: Rect) -> Rect {
    Rect::new(
        sidebar.x,
        sidebar.y.saturating_add(1),
        sidebar.width.saturating_sub(1),
        sidebar.height.saturating_sub(1),
    )
}

pub fn render(frame: &mut Frame, ctx: &RenderCtx, fx: &mut Animations) {
    let full = frame.area();
    let layout = areas(full, ctx.sidebar.prefs);
    let body = layout.body;

    if let Some(rect) = layout.sidebar {
        draw_sidebar(frame, ctx, rect);
    }

    // An empty workspace says so rather than showing a blank screen that looks
    // like a hang.
    if ctx.tree.is_empty() {
        let note = Paragraph::new("No panes. % opens one, i imports a tmux window.")
            .style(Style::default().fg(Color::DarkGray))
            .centered();
        frame.render_widget(note, Rect::new(body.x, body.y + body.height / 2, body.width, 1));
    } else {
        draw_node(frame, ctx, fx, ctx.tree.root);
    }

    if let Some(Drag::Pane { id, over: Some((target, zone)) }) = ctx.drag {
        draw_drop_preview(frame, ctx, id, target, zone);
    }

    if let Status::Reconnecting { attempts, reason } = ctx.status {
        draw_banner(frame, body, *attempts, reason.as_deref(), ctx.theme);
    }

    draw_status_bar(frame, layout.bar, ctx);

    if let Some(prompt) = ctx.prompt {
        draw_prompt(frame, full, prompt, ctx.theme);
    }
    if let Some(question) = ctx.confirm {
        draw_confirm(frame, full, question, ctx.theme);
    }
    if ctx.show_help {
        draw_help(frame, full, ctx.theme);
    }

    // Effects paint over the finished frame, so an animation can dissolve or
    // reform whatever was just drawn without any widget knowing about it.
    fx.process(frame.buffer_mut(), body);
}

fn draw_node(frame: &mut Frame, ctx: &RenderCtx, fx: &Animations, id: NodeId) {
    let Some(rect) = ctx.rects.get(id).copied() else { return };
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    if ctx.tree.is_leaf(id) {
        draw_leaf(frame, ctx, fx, id, rect);
        return;
    }
    let Some(container) = ctx.tree.container(id) else { return };
    match container.layout {
        Layout::SplitH | Layout::SplitV => {
            for child in &container.children {
                draw_node(frame, ctx, fx, *child);
            }
        }
        Layout::Tabbed | Layout::Stacked => {
            // A group whose rows were folded into the list above it draws
            // none of its own here; they are already on screen, under the row
            // that names it.
            if !ctx.tree.header_hoisted(id) {
                draw_header(frame, ctx, id, rect);
            }
            if let Some(visible) = ctx.tree.visible_child(id) {
                draw_node(frame, ctx, fx, visible);
            }
        }
    }
    if ctx.tree.focused == id {
        outline_selection(frame, ctx, id, rect);
    }
}

/// Outline a selected container in the active color, over the frames already
/// drawn inside it. Only box-drawing cells on its edge change, so titles and
/// content stay as they were and the panes inside still read as unfocused.
fn outline_selection(frame: &mut Frame, ctx: &RenderCtx, id: NodeId, rect: Rect) {
    let header = ctx.tree.header_height(id, rect);
    let body = Rect::new(rect.x, rect.y + header, rect.width, rect.height.saturating_sub(header));
    if body.width == 0 || body.height == 0 {
        return;
    }
    let (right, bottom) = (body.right() - 1, body.bottom() - 1);
    let edge = (body.x..=right)
        .flat_map(|x| [(x, body.y), (x, bottom)])
        .chain((body.y..=bottom).flat_map(|y| [(body.x, y), (right, y)]));
    let buffer = frame.buffer_mut();
    for (x, y) in edge {
        if let Some(cell) = buffer.cell_mut((x, y)) {
            if matches!(cell.symbol(), "─" | "│" | "┌" | "┐" | "└" | "┘") {
                cell.set_fg(ctx.theme.active);
            }
        }
    }
}

/// A tab or stack title's style. A selected group shows its other titles the
/// way the sidebar shows a selected row, beside its outline.
fn title_style(ctx: &RenderCtx, group: NodeId, shown: bool, focused_group: bool) -> Style {
    let base = Style::default().bg(ctx.theme.bar_bg);
    if shown && focused_group {
        // The one row the keys are going to: the only loud thing in here.
        base.fg(ctx.theme.active).add_modifier(Modifier::BOLD)
    } else if shown {
        base.fg(ctx.theme.bar_fg).add_modifier(Modifier::BOLD)
    } else if ctx.tree.focused == group {
        base.fg(ctx.theme.active)
    } else {
        // Faint rather than a grey of our own: the header's colors are the
        // user's tmux status colors, and a fixed grey fights half of them.
        base.fg(ctx.theme.bar_fg).add_modifier(Modifier::DIM)
    }
}

/// The header's quiet tone, for everything that is structure rather than a
/// name: the guides, the rule, the dot between two tabs.
fn faint(ctx: &RenderCtx) -> Style {
    Style::default().bg(ctx.theme.bar_bg).fg(ctx.theme.bar_fg).add_modifier(Modifier::DIM)
}

/// Whether this node holds the focus, directly or through its children.
fn on_focus_path(tree: &Tree, id: NodeId) -> bool {
    let mut cur = tree.focused_leaf();
    while let Some(node) = cur {
        if node == id {
            return true;
        }
        cur = tree.parent(node);
    }
    false
}

fn draw_leaf(frame: &mut Frame, ctx: &RenderCtx, fx: &Animations, id: NodeId, rect: Rect) {
    let Some(leaf) = ctx.tree.leaf(id) else { return };
    // The selection itself, so the panes inside a selected container are drawn
    // unfocused and the container's outline is what stands out.
    let focused = ctx.tree.focused == id;
    let dragging = matches!(ctx.drag, Some(Drag::Pane { id: dragged, .. }) if dragged == id);

    let border_style = if focused {
        Style::default().fg(ctx.theme.active).add_modifier(Modifier::BOLD)
    } else if dragging {
        Style::default().fg(ctx.theme.icon)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    // The title carries the facts that change how the pane behaves: extra tmux
    // panes inside the window, flow control kicking in, and how far back into
    // its history it is scrolled.
    let (paused, history) = ctx
        .terms
        .get(&leaf.pane)
        .and_then(|t| t.lock().ok().map(|t| (t.paused, t.history_offset())))
        .unwrap_or((false, None));
    let mut title = String::new();
    title.push(' ');
    if leaf.title.is_empty() {
        title.push_str(if leaf.window.is_empty() { "pane" } else { &leaf.window });
    } else {
        title.push_str(&leaf.title);
    }
    if leaf.panes > 1 {
        // Only the active pane is drawn, so say so, and say how to fix it.
        title.push_str(&format!(" [{} tmux panes, u unpacks]", leaf.panes));
    }
    if let Some(offset) = history {
        title.push_str(&format!(" [history -{offset}]"));
    }
    if paused {
        title.push_str(" [paused]");
    }
    title.push(' ');

    let block =
        Block::default().borders(Borders::ALL).border_style(border_style).title(Span::styled(
            truncate(&title, rect.width.saturating_sub(2) as usize),
            if focused {
                Style::default().fg(ctx.theme.active).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            },
        ));
    frame.render_widget(block, rect);

    if rect.width < MIN_LEAF || rect.height < MIN_LEAF {
        return;
    }
    let content = content_rect(rect);

    // A frozen snapshot stands in while a drag is moving this pane around:
    // the live PTY is deliberately not being resized per frame, so its screen
    // is still the old shape and blitting the captured cells is both cheaper
    // and less jarring than stretching a mismatched screen.
    if fx.frozen_matches(id, ctx.terms.generation(&leaf.pane)) {
        frame.render_widget(Clear, content);
        fx.blit_frozen(id, content, frame.buffer_mut());
        return;
    }

    let Some(term) = ctx.terms.get(&leaf.pane) else {
        frame.render_widget(Clear, content);
        return;
    };
    let Ok(guard) = term.lock() else { return };
    // A pane scrolled back shows its history view; its live screen keeps
    // taking output underneath.
    let screen = guard.shown();
    let scrolled_back = guard.history_offset().is_some();

    // A screen whose size does not match the rect is a pane tmux has not been
    // told about yet (mid-drag, or one frame behind a resize). Clearing first
    // means the stale frame shows as itself instead of bleeding into whatever
    // was underneath.
    if screen.size() != (content.height, content.width) {
        frame.render_widget(Clear, content);
    }
    // One cursor, the terminal's own. tui-term would also paint a reversed
    // cell at every pane's cursor, and under the terminal's block cursor that
    // cell inverts back, so the cursor you are typing at disappears.
    let cursor = tui_term::widget::Cursor::default().visibility(false);
    frame.render_widget(tui_term::widget::PseudoTerminal::new(screen).cursor(cursor), content);
    // A press alone is not a selection yet, so it marks no cell.
    if let Some(selection) = ctx.selection.filter(|s| s.id == id && !s.is_click()) {
        highlight(frame, content, &selection);
    }

    // And only where keys actually go: in normal mode they are commands, and
    // nothing is typed into history.
    let typing = matches!(ctx.mode, Mode::Interactive | Mode::Prefix);
    if focused && typing && !scrolled_back && !screen.hide_cursor() {
        let (row, col) = screen.cursor_position();
        if row < content.height && col < content.width {
            frame.set_cursor_position((content.x + col, content.y + row));
        }
    }
}

/// Show a selection by reversing the cells it covers over what the pane drew,
/// as a terminal does: a cell already in reverse video reads normal inside it.
fn highlight(frame: &mut Frame, content: Rect, selection: &crate::copy::Selection) {
    let buffer = frame.buffer_mut();
    for row in 0..content.height {
        for col in 0..content.width {
            if selection.contains(col, row) {
                if let Some(cell) = buffer.cell_mut((content.x + col, content.y + row)) {
                    cell.modifier ^= Modifier::REVERSED;
                }
            }
        }
    }
}

/// A group's chrome: its strip or its title list, with the rows of the groups
/// nested inside it folded in under the rows that name them, indented by how
/// deep they are. See [`Tree::header_rows`].
fn draw_header(frame: &mut Frame, ctx: &RenderCtx, id: NodeId, rect: Rect) {
    let height = ctx.tree.header_height(id, rect);
    if height == 0 {
        return;
    }
    let header = Rect::new(rect.x, rect.y, rect.width, height);
    frame.render_widget(Paragraph::new("").style(Style::default().bg(ctx.theme.bar_bg)), header);
    for line in ctx.tree.header_lines(id, rect).into_iter().take(usize::from(height)) {
        if line.rect.width == 0 {
            continue;
        }
        draw_guide(frame, ctx, rect, line);
        match line.band {
            Band::Tabs { group } => draw_tab_row(frame, ctx, group, line.rect),
            Band::Title { group, index } => draw_stack_row(frame, ctx, group, index, line),
            // The header's own edge: what separates the chrome from the pane
            // below it now that no row is filled with color.
            Band::Rule => {
                let rule = "\u{2500}".repeat(usize::from(line.rect.width));
                frame.render_widget(Paragraph::new(rule).style(faint(ctx)), line.rect);
            }
        }
    }
}

/// The `\u{2514}` or `\u{251c}` in the two columns in front of a nested row, so
/// the nesting is drawn rather than counted out in blank columns.
fn draw_guide(frame: &mut Frame, ctx: &RenderCtx, header: Rect, line: crate::tree::HeaderLine) {
    let glyph = match line.guide {
        Guide::None => return,
        Guide::Branch => "\u{251c}\u{2500}",
        Guide::Last => "\u{2514}\u{2500}",
    };
    let Some(x) = line.rect.x.checked_sub(tree::HEADER_INDENT) else { return };
    if x < header.x {
        return;
    }
    frame.render_widget(
        Paragraph::new(glyph).style(faint(ctx)),
        Rect::new(x, line.rect.y, tree::HEADER_INDENT, 1),
    );
}

/// One tabbed container's strip: its tabs packed from the left, with a dot
/// between them, rather than stretched to equal shares of the width.
fn draw_tab_row(frame: &mut Frame, ctx: &RenderCtx, group: NodeId, line: Rect) {
    let Some(container) = ctx.tree.container(group) else { return };
    let visible = ctx.tree.visible_child(group);
    let focused_group = on_focus_path(ctx.tree, group);
    let tabs = ctx.tree.tab_layout(group, line);
    for (index, (span, name)) in tabs.iter().enumerate() {
        let Some(child) = container.children.get(index).copied() else { continue };
        if span.width == 0 {
            continue;
        }
        let shown = Some(child) == visible;
        let label = format!("{} {name}", marker(shown));
        // A tab the strip has scrolled off on its left keeps its tail columns,
        // so it has to show its tail: its head there reads as a whole tab that
        // is not the one being pointed at.
        let width = usize::from(span.width);
        let text = if span.x == line.x && columns(&label) > width {
            tail(&label, width)
        } else {
            truncate(&label, width)
        };
        frame.render_widget(
            Paragraph::new(text).style(title_style(ctx, group, shown, focused_group)),
            *span,
        );
        // The separator belongs to neither tab, which is also why a click on
        // it picks nothing.
        let gap = Rect::new(span.right(), line.y, tree::TAB_SEPARATOR, 1);
        if index + 1 < tabs.len() && tabs[index + 1].0.width > 0 && gap.right() <= line.right() {
            frame.render_widget(Paragraph::new(" \u{b7} ").style(faint(ctx)), gap);
        }
    }
}

/// One row of a stacked container's list: the child it names, and whether that
/// is the one on screen. The one on screen carries the accent bar; nothing is
/// filled, so three nested rows no longer read as three equally loud bands.
fn draw_stack_row(
    frame: &mut Frame,
    ctx: &RenderCtx,
    group: NodeId,
    index: usize,
    line: crate::tree::HeaderLine,
) {
    let Some(container) = ctx.tree.container(group) else { return };
    let Some(child) = container.children.get(index).copied() else { return };
    let selected = ctx.tree.visible_child(group) == Some(child);
    // One glyph in front of the name, never two: a nested row already has a
    // guide at its left edge, so the accent bar is the outermost list's.
    let accent = match (selected, line.guide) {
        (_, Guide::Branch | Guide::Last) => "",
        (true, Guide::None) => "\u{258c}",
        (false, Guide::None) => " ",
    };
    let label = format!("{accent}{} {}", marker(selected), ctx.tree.node_label(child));
    frame.render_widget(
        Paragraph::new(truncate(&label, line.rect.width as usize)).style(title_style(
            ctx,
            group,
            selected,
            on_focus_path(ctx.tree, group),
        )),
        line.rect,
    );
}

/// Every header row says the same thing the same way: pointing down is the
/// one on screen, pointing right is one that is not. Colour says it too, but
/// only this survives a theme with little contrast, or a screenshot of one.
fn marker(shown: bool) -> &'static str {
    if shown {
        "\u{25be}"
    } else {
        "\u{25b8}"
    }
}

fn draw_drop_preview(
    frame: &mut Frame,
    ctx: &RenderCtx,
    dragged: NodeId,
    target: NodeId,
    zone: Zone,
) {
    let Some(rect) = ctx.rects.get(target).copied() else { return };
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let preview = hit::preview_rect(rect, zone);
    let style = Style::default().fg(ctx.theme.icon).add_modifier(Modifier::BOLD);
    let label = format!(" {} {} ", ctx.tree.node_label(dragged), zone.label());
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_style(style)
            .title(Span::styled(truncate(&label, preview.width.saturating_sub(2) as usize), style)),
        preview,
    );
}

fn draw_banner(frame: &mut Frame, body: Rect, attempts: u32, reason: Option<&str>, theme: &Theme) {
    let text = match reason {
        Some(r) => format!(" tmux connection lost ({r}); reconnecting (attempt {attempts}) "),
        None => format!(" tmux connection lost; reconnecting (attempt {attempts}) "),
    };
    let width = (text.len() as u16).min(body.width);
    let rect = Rect::new(body.x + (body.width.saturating_sub(width)) / 2, body.y, width, 1);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(text).style(
            Style::default().bg(theme.pill_bg).fg(theme.pill_fg).add_modifier(Modifier::BOLD),
        ),
        rect,
    );
}

/// The mode label in the bar, which doubles as the button that switches modes.
pub fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Normal => " NORMAL ",
        Mode::Interactive => " INTERACT ",
        Mode::Resize => " RESIZE ",
        Mode::Prefix => " PREFIX ",
    }
}

/// Where the mode label sits. Drawing and clicking both go through this, so a
/// click on the label cannot miss it when the label changes width.
pub fn mode_pill(bar: Rect, mode: Mode) -> Rect {
    Rect::new(bar.x, bar.y, (mode_label(mode).len() as u16).min(bar.width), 1)
}

fn draw_status_bar(frame: &mut Frame, bar: Rect, ctx: &RenderCtx) {
    let theme = ctx.theme;
    let bar_style = Style::default().bg(theme.bar_bg).fg(theme.bar_fg);
    frame.render_widget(Paragraph::new("").style(bar_style), bar);

    let p = ctx.prefix_label;
    let typing = ctx.sidebar.filter_typing;
    let hints = match (ctx.mode, ctx.sidebar.prefs.view, ctx.sidebar.prefs.visible) {
        (Mode::Normal, _, true) if typing => {
            "type to filter  Enter act on the selection  Esc clear".to_string()
        }
        (Mode::Normal, View::Sessions, true) => {
            "j/k select  Enter import  h/l fold  n new  r rename  x kill  A attach  / filter  Tab workspace  ? help  q quit"
                .to_string()
        }
        (Mode::Normal, View::Snapshots, true) => {
            "j/k select  Enter restore  x delete  / filter  Esc back  ? help  q quit".to_string()
        }
        (Mode::Normal, View::Workspaces, true) => {
            "j/k select  Enter switch  1-9 switch  n new  / filter  Esc back  ? help  q quit"
                .to_string()
        }
        (Mode::Normal, _, _) => "hjkl focus  HJKL move  Enter interact  %/\" split  w/s tab/stack  , rename  : tmux  x close  S/R snapshots  W workspaces  m send  / filter  t/Tab sidebar  </> width  ? help  q quit"
            .to_string(),
        (Mode::Interactive, _, _) => {
            format!("{p} d  back to normal    {p} <key>  command    everything else goes to the pane")
        }
        (Mode::Resize, _, _) => "h/j/k/l move the border that way  Esc done".to_string(),
        (Mode::Prefix, _, _) => {
            format!("d  back to normal    a command key    {p} again sends it through")
        }
    };
    let label = mode_label(ctx.mode);
    let pill = mode_pill(bar, ctx.mode);
    frame.render_widget(
        Paragraph::new(label).style(
            Style::default().bg(theme.pill_bg).fg(theme.pill_fg).add_modifier(Modifier::BOLD),
        ),
        pill,
    );

    let offset = pill.width + 1;
    let rest = Rect::new(bar.x + offset, bar.y, bar.width.saturating_sub(offset), 1);
    let mut spans = Vec::new();
    if let Some(message) = ctx.message {
        spans.push(Span::styled(message.to_string(), bar_style.add_modifier(Modifier::BOLD)));
    } else {
        spans.push(Span::styled(hints.to_string(), bar_style));
    }
    // Facts about the workspace itself go on the right of the same row: the
    // session everything lives in, and whether another instance is watching.
    let mut right = format!(" {}", ctx.session);
    if ctx.followers > 0 {
        right.push_str(&format!("  +{} watching", ctx.followers));
    }
    let right_width = (right.len() as u16).min(rest.width);
    let left_width = rest.width.saturating_sub(right_width);
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(bar_style),
        Rect::new(rest.x, rest.y, left_width, 1),
    );
    frame.render_widget(
        Paragraph::new(right).style(bar_style.add_modifier(Modifier::DIM)).right_aligned(),
        Rect::new(rest.x + left_width, rest.y, right_width, 1),
    );
}

fn draw_sidebar(frame: &mut Frame, ctx: &RenderCtx, rect: Rect) {
    let theme = ctx.theme;
    // The divider is a solid column in the status-bar color, the same chrome
    // ttree's own sidebar uses, glyph and background both so fonts that draw
    // U+2588 with hairline gaps show no seams.
    let divider = Rect::new(rect.x + rect.width.saturating_sub(1), rect.y, 1, rect.height);
    let bar = Style::default().fg(theme.bar_bg).bg(theme.bar_bg);
    for y in divider.y..divider.y + divider.height {
        frame.buffer_mut()[(divider.x, y)].set_symbol("█").set_style(bar);
    }

    let title =
        sidebar_title(ctx.sidebar.prefs.view, ctx.sidebar.filter, ctx.sidebar.filter_typing);
    let inner_width = rect.width.saturating_sub(1);
    frame.render_widget(
        Paragraph::new(truncate(&title, inner_width as usize))
            .style(Style::default().fg(theme.active).add_modifier(Modifier::BOLD)),
        Rect::new(rect.x, rect.y, inner_width, 1),
    );

    let area = sidebar_rows_area(rect);
    frame.render_widget(Clear, area);
    let visible =
        ctx.sidebar.rows.iter().enumerate().skip(ctx.sidebar.offset).take(area.height as usize);
    for (line, (index, row)) in visible.enumerate() {
        let y = area.y + line as u16;
        let marker = match (&row.kind, row.expanded) {
            (RowKind::Container(_), _) | (RowKind::Session(_), true) => "▾ ",
            (RowKind::Session(_), false) => "▸ ",
            (RowKind::Leaf(_), _)
            | (RowKind::Window { .. }, _)
            | (RowKind::Snapshot(_), _)
            | (RowKind::Workspace { .. }, _) => "• ",
        };
        let tiled = matches!(row.kind, RowKind::Window { tiled: true, .. });
        let indent = "  ".repeat(row.depth as usize);
        let text = format!(" {indent}{marker}{}{}", row.label, if tiled { " ●" } else { "" });
        let selected = ctx.sidebar.selected == Some(index);
        let style = if selected {
            Style::default().bg(theme.selection_bg).fg(theme.active).add_modifier(Modifier::BOLD)
        } else if row.dim {
            Style::default().fg(Color::DarkGray)
        } else if matches!(row.kind, RowKind::Container(_) | RowKind::Session(_)) {
            Style::default().fg(theme.icon)
        } else {
            Style::default()
        };
        frame.render_widget(
            Paragraph::new(truncate(&text, area.width as usize)).style(style),
            Rect::new(area.x, y, area.width, 1),
        );
    }
}

fn draw_confirm(frame: &mut Frame, area: Rect, question: &str, theme: &Theme) {
    // Wrapped, with the answer on a line of its own. This was one line
    // truncated to the box, which was fine for "Close htop and its 1 pane?"
    // and not for the question a guarded tmux command asks: those run past a
    // hundred columns, and the first thing the truncation took was the
    // `[y/N]` that says how to answer.
    let width = 56u16.min(area.width).max(20.min(area.width));
    let inner = usize::from(width.saturating_sub(4)).max(1);
    let mut lines: Vec<Line> =
        wrap_columns(question, inner).into_iter().map(|l| Line::from(format!(" {l}"))).collect();
    lines.push(Line::from(" [y/N]"));
    let height = (lines.len() as u16).saturating_add(2).min(area.height);
    let rect = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().fg(theme.icon))
            .block(Block::default().borders(Borders::ALL).title(" Confirm ")),
        rect,
    );
}

/// Break a line into lines of at most `width` columns, on spaces.
///
/// A word longer than the width is left alone rather than cut: a path or an
/// id is more use whole and overflowing than neatly halved.
fn wrap_columns(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let extra = if line.is_empty() { 0 } else { 1 };
        if !line.is_empty() && columns(&line) + extra + columns(word) > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn draw_prompt(frame: &mut Frame, area: Rect, prompt: &Prompt, theme: &Theme) {
    let width = 56u16.min(area.width);
    let height = 4u16.min(area.height);
    let rect = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    let text = vec![
        Line::from(Span::styled(format!(" {}█", prompt.input), Style::default())),
        Line::from(Span::styled(format!(" {}", prompt.hint), Style::default().fg(Color::DarkGray))),
    ];
    frame.render_widget(
        Paragraph::new(text).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {} ", prompt.title))
                .border_style(Style::default().fg(theme.active)),
        ),
        rect,
    );
}

fn draw_help(frame: &mut Frame, area: Rect, theme: &Theme) {
    let line = |(keys, what): &(&str, &str)| -> Line<'static> {
        if keys.is_empty() {
            Line::from("")
        } else if what.is_empty() {
            // A section heading.
            Line::from(Span::styled(
                format!(" {keys}"),
                Style::default().fg(theme.icon).add_modifier(Modifier::BOLD),
            ))
        } else {
            Line::from(vec![
                Span::styled(
                    format!("   {keys:<18}"),
                    Style::default().fg(theme.active).add_modifier(Modifier::BOLD),
                ),
                Span::raw((*what).to_string()),
            ])
        }
    };

    // Normal mode is one column and everything else another, side by side
    // when the terminal is wide enough: stacked, the full help is taller than
    // a 24-row terminal and its last section would simply be cut off.
    let split = keymap::HELP.iter().position(|(k, _)| k.is_empty()).unwrap_or(keymap::HELP.len());
    let (left, right) = keymap::HELP.split_at(split);
    let right = right.get(1..).unwrap_or(&[]);
    let two_columns = area.width >= 110;

    let (width, height) = if two_columns {
        (area.width.min(130), (left.len().max(right.len()) as u16 + 2).min(area.height))
    } else {
        (area.width.min(76), (keymap::HELP.len() as u16 + 2).min(area.height))
    };
    let rect = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" ttree ")
        .border_style(Style::default().fg(theme.active));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    if two_columns {
        let half = inner.width / 2;
        frame.render_widget(
            Paragraph::new(left.iter().map(line).collect::<Vec<_>>()),
            Rect::new(inner.x, inner.y, half, inner.height),
        );
        frame.render_widget(
            Paragraph::new(right.iter().map(line).collect::<Vec<_>>()),
            Rect::new(inner.x + half, inner.y, inner.width - half, inner.height),
        );
    } else {
        frame.render_widget(
            Paragraph::new(keymap::HELP.iter().map(line).collect::<Vec<_>>()),
            inner,
        );
    }
}

/// Cut a label to fit, on a character boundary, with an ellipsis when it had to
/// lose something.
fn truncate(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if columns(s) <= width {
        return s.to_string();
    }
    if width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut taken = 0usize;
    for c in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if taken + w > width - 1 {
            break;
        }
        out.push(c);
        taken += w;
    }
    out.push('…');
    out
}

/// The columns a string takes on screen, which is not how many chars it holds:
/// a CJK name or an emoji is two columns per char, and everything here packs,
/// truncates and hit-tests in columns.
fn columns(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(s)
}

/// The last `width` columns of a string, for a tab the strip has scrolled off
/// on its left: the columns it keeps are its tail, so drawing its head there
/// showed a marker and the start of a name where the end of another name
/// belonged, and every partly scrolled tab read as a different tab.
fn tail(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut out: Vec<char> = Vec::new();
    let mut taken = 0usize;
    for c in s.chars().rev() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if taken + w > width {
            break;
        }
        out.push(c);
        taken += w;
    }
    out.iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Leaf;
    use ratatui::backend::{Backend, TestBackend};
    use ratatui::Terminal;

    fn theme() -> Theme {
        Theme::default()
    }

    struct Harness {
        tree: Tree,
        terms: std::sync::Arc<Terms>,
        selection: Option<crate::copy::Selection>,
    }

    fn harness() -> (Harness, NodeId, NodeId) {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("left"));
        let b = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("right")).unwrap();
        let terms = Terms::new();
        terms.ensure("%1", 22, 38);
        terms.ensure("%2", 22, 38);
        (Harness { tree, terms, selection: None }, a, b)
    }

    /// Draw with the sidebar hidden, which is what the pane-level tests want:
    /// their coordinates are then plain terminal coordinates.
    fn draw(h: &Harness, area: Rect, mode: Mode, drag: Option<Drag>, help: bool) -> String {
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        draw_with(h, area, mode, drag, help, hidden, &[], None, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_with(
        h: &Harness,
        area: Rect,
        mode: Mode,
        drag: Option<Drag>,
        help: bool,
        prefs: sidebar::Prefs,
        rows: &[sidebar::Row],
        selected: Option<usize>,
        confirm: Option<&str>,
    ) -> String {
        let terminal = render_to(h, area, mode, drag, help, prefs, rows, selected, confirm);
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The terminal after one frame, for tests that need more than the text:
    /// cell styles, or where the real cursor was left.
    #[allow(clippy::too_many_arguments)]
    fn render_to(
        h: &Harness,
        area: Rect,
        mode: Mode,
        drag: Option<Drag>,
        help: bool,
        prefs: sidebar::Prefs,
        rows: &[sidebar::Row],
        selected: Option<usize>,
        confirm: Option<&str>,
    ) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let rects = h.tree.layout(body_area(area, &prefs));
        let theme = theme();
        let status = Status::Live;
        let mut fx = Animations::new();
        terminal
            .draw(|frame| {
                let ctx = RenderCtx {
                    tree: &h.tree,
                    rects: &rects,
                    terms: &h.terms,
                    theme: &theme,
                    status: &status,
                    mode,
                    drag,
                    message: None,
                    show_help: help,
                    prompt: None,
                    followers: 0,
                    session: "ttree-tile",
                    sidebar: SidebarCtx {
                        prefs: &prefs,
                        rows,
                        selected,
                        offset: 0,
                        filter: None,
                        filter_typing: false,
                    },
                    prefix_label: "C-b",
                    confirm,
                    selection: h.selection,
                };
                render(frame, &ctx, &mut fx);
            })
            .unwrap();
        terminal
    }

    #[test]
    fn there_is_one_cursor_and_it_marks_where_typing_goes() {
        let (h, a, b) = harness();
        let area = Rect::new(0, 0, 80, 24);
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        let rects = h.tree.layout(body_area(area, &hidden));
        assert_eq!(h.tree.focused_leaf(), Some(b));
        // Both programs leave their cursor over a character.
        ttree_core::control_mode::OutputSink::output(&*h.terms, "%1", b"abc\x1b[2D");
        ttree_core::control_mode::OutputSink::output(&*h.terms, "%2", b"typed\x1b[3D");
        let (left, right) = (content_rect(rects[a]), content_rect(rects[b]));
        let frame = |mode| render_to(&h, area, mode, None, false, hidden.clone(), &[], None, None);
        let reversed = |t: &Terminal<TestBackend>, x, y| {
            t.backend().buffer()[(x, y)].modifier.contains(Modifier::REVERSED)
        };

        // No pane paints a cursor of its own: stacked under the terminal's real
        // block cursor, a reversed cell inverts back and the cursor vanishes.
        let normal = frame(Mode::Normal);
        assert!(!reversed(&normal, left.x + 1, left.y), "unfocused pane drew a cursor");
        assert!(!reversed(&normal, right.x + 2, right.y), "focused pane drew a second cursor");
        // In normal mode keys are commands, so no cursor claims they go anywhere.
        assert!(!normal.backend().cursor_visible(), "normal mode showed a cursor");

        // Interacting, the terminal's own cursor sits on the program's.
        let mut typing = frame(Mode::Interactive);
        assert!(!reversed(&typing, right.x + 2, right.y));
        assert!(typing.backend().cursor_visible(), "interactive mode hid the cursor");
        assert_eq!(
            typing.backend_mut().get_cursor_position().unwrap(),
            ratatui::layout::Position::new(right.x + 2, right.y)
        );

        // A program that hides its cursor gets no cursor.
        ttree_core::control_mode::OutputSink::output(&*h.terms, "%2", b"\x1b[?25l");
        let hiding = frame(Mode::Interactive);
        assert!(!hiding.backend().cursor_visible());
    }

    #[test]
    fn a_selected_container_is_outlined_and_its_panes_are_drawn_unfocused() {
        // A tabbed root over `left` and `right`, with `right` showing.
        let (mut h, a, _b) = harness();
        h.tree.retype(a, Layout::Tabbed);
        let area = Rect::new(0, 0, 80, 24);
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        let theme = theme();
        let cell = |t: &Terminal<TestBackend>, x: u16, y: u16| t.backend().buffer()[(x, y)].clone();
        // The body starts under the tab strip and the rule below it: its
        // corners are the shown pane's.
        let (top_left, bottom_right, title, hidden_tab) = ((0, 2), (79, 22), (2, 2), (0, 0));

        let pane = render_to(&h, area, Mode::Normal, None, false, hidden.clone(), &[], None, None);
        let corner = cell(&pane, top_left.0, top_left.1);
        assert_eq!(corner.symbol(), "┌");
        assert_eq!(corner.fg, theme.active);
        assert!(corner.modifier.contains(Modifier::BOLD), "a focused pane's frame is bold");
        assert_eq!(cell(&pane, title.0, title.1).fg, theme.active);
        // Every tab is marked as a stack row is: this one is not the one
        // showing, so it points right, and its name follows the marker.
        assert_eq!(cell(&pane, hidden_tab.0, hidden_tab.1).symbol(), "\u{25b8}");
        assert_eq!(cell(&pane, hidden_tab.0 + 2, hidden_tab.1).symbol(), "l");
        assert_eq!(cell(&pane, hidden_tab.0, hidden_tab.1).fg, theme.bar_fg);

        h.tree.focus(h.tree.root);
        let group = render_to(&h, area, Mode::Normal, None, false, hidden.clone(), &[], None, None);
        let corner = cell(&group, top_left.0, top_left.1);
        assert_eq!(corner.symbol(), "┌");
        assert_eq!(corner.fg, theme.active, "the outline is in the active color");
        assert!(!corner.modifier.contains(Modifier::BOLD), "but not as loud as a focused pane");
        assert_eq!(cell(&group, bottom_right.0, bottom_right.1).symbol(), "┘");
        assert_eq!(cell(&group, bottom_right.0, bottom_right.1).fg, theme.active);
        assert_eq!(cell(&group, title.0, title.1).symbol(), "r");
        assert_eq!(cell(&group, title.0, title.1).fg, Color::Gray, "the pane inside is unfocused");
        assert_eq!(cell(&group, hidden_tab.0, hidden_tab.1).fg, theme.active);
        assert!(!group.backend().cursor_visible());

        // In a split, only the outside edge is outlined, not the border between.
        let (mut h, a, _b) = harness();
        h.tree.focus(h.tree.root);
        let split = render_to(&h, area, Mode::Normal, None, false, hidden.clone(), &[], None, None);
        let rects = h.tree.layout(body_area(area, &hidden));
        let inner_edge = rects[a].x + rects[a].width - 1;
        assert_eq!(cell(&split, 0, 5).fg, theme.active);
        assert_eq!(cell(&split, 79, 5).fg, theme.active);
        assert_eq!(cell(&split, inner_edge, 5).symbol(), "│");
        assert_eq!(cell(&split, inner_edge, 5).fg, Color::DarkGray);
    }

    #[test]
    fn both_panes_are_drawn_with_their_titles() {
        let (h, _a, _b) = harness();
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        assert!(out.contains("left"), "{out}");
        assert!(out.contains("right"), "{out}");
        // The command bar is on the last row, and it starts in normal mode.
        let last = out.lines().last().unwrap();
        assert!(last.contains("NORMAL"), "{last}");
    }

    #[test]
    fn pane_content_reaches_the_screen() {
        let (h, _a, _b) = harness();
        h.terms.ensure("%1", 22, 38);
        ttree_core::control_mode::OutputSink::output(&*h.terms, "%1", b"hello from tmux");
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        assert!(out.contains("hello from tmux"), "{out}");
    }

    #[test]
    fn a_scrolled_back_pane_draws_its_history_and_says_how_far_back() {
        let (h, _a, _b) = harness();
        let area = Rect::new(0, 0, 80, 24);
        ttree_core::control_mode::OutputSink::output(&*h.terms, "%1", b"live output");
        h.terms.aim_history("%1", 42, 100, 22, 38);
        h.terms.fill_history("%1", 42, 22, 38, Some(b"\x1b[H\x1b[2JLINE-7"));
        let out = draw(&h, area, Mode::Normal, None, false);
        assert!(out.contains("LINE-7"), "{out}");
        assert!(!out.contains("live output"), "the live screen shows through:\n{out}");
        assert!(out.contains("left [history -42]"), "the chrome does not say so:\n{out}");

        // History has no cursor to type at, even in the focused pane inside it.
        h.terms.aim_history("%2", 3, 100, 22, 38);
        h.terms.fill_history("%2", 3, 22, 38, Some(b"old"));
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        let typing = render_to(&h, area, Mode::Interactive, None, false, hidden, &[], None, None);
        assert!(!typing.backend().cursor_visible(), "a cursor was placed over history");

        h.terms.close_history("%1");
        let out = draw(&h, area, Mode::Normal, None, false);
        assert!(out.contains("live output") && !out.contains("left [history"), "{out}");
    }

    #[test]
    fn a_selection_is_drawn_reversed_over_exactly_its_cells() {
        let (mut h, a, b) = harness();
        ttree_core::control_mode::OutputSink::output(&*h.terms, "%1", b"hello world\r\nnext");
        let area = Rect::new(0, 0, 80, 24);
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        let rects = h.tree.layout(body_area(area, &hidden));
        let (left, right) = (content_rect(rects[a]), content_rect(rects[b]));
        h.selection = Some(crate::copy::Selection { id: a, anchor: (6, 0), head: (1, 1) });
        let t = render_to(&h, area, Mode::Normal, None, false, hidden.clone(), &[], None, None);
        let reversed =
            |x: u16, y: u16| t.backend().buffer()[(x, y)].modifier.contains(Modifier::REVERSED);
        assert!(!reversed(left.x + 5, left.y), "before the start");
        assert!((6..left.width).all(|c| reversed(left.x + c, left.y)), "the rest of the first row");
        assert!(reversed(left.x, left.y + 1) && reversed(left.x + 1, left.y + 1));
        assert!(!reversed(left.x + 2, left.y + 1), "after the end");
        assert!(!reversed(right.x + 6, right.y), "only in the pane it belongs to");
        // The text itself is still there under the highlight.
        assert_eq!(t.backend().buffer()[(left.x + 6, left.y)].symbol(), "w");

        // A press that has not moved marks nothing.
        h.selection = Some(crate::copy::Selection::new(a, (6, 0)));
        let t = render_to(&h, area, Mode::Normal, None, false, hidden, &[], None, None);
        assert!(!t.backend().buffer()[(left.x + 6, left.y)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn a_stack_nested_in_a_stack_is_indented_under_its_parent() {
        // A stacked root holding `left` and a stacked container of
        // `right` and `deep`, with `deep` focused so both lists are drawn.
        let (mut h, a, b) = harness();
        h.tree.retype(a, Layout::Stacked);
        let c = h.tree.split(b, Layout::SplitV, Leaf::new("@3", "%3").with_title("deep")).unwrap();
        h.terms.ensure("%3", 5, 20);
        h.tree.retype(c, Layout::Stacked);
        h.tree.focus(c);
        assert_ne!(
            h.tree.parent(c),
            Some(h.tree.root),
            "the inner stack must be its own container"
        );

        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        let marker_column = |needle: &str| -> usize {
            let line = out
                .lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing:\n{out}"));
            line.chars().position(|ch| ch == '▾' || ch == '▸').unwrap()
        };
        // The outer rows keep a column for the accent bar; the nested rows
        // hang off a guide two columns in, so the two lists never read as one.
        assert_eq!(marker_column("left"), 1, "{out}");
        assert_eq!(marker_column("stacked (2)"), 1, "{out}");
        assert_eq!(marker_column("right"), 2, "{out}");
        assert_eq!(marker_column("deep"), 2, "{out}");
    }

    #[test]
    fn a_nested_groups_header_sits_under_its_own_row_not_below_the_list() {
        // A stack of three whose middle child is a tabbed pair. Its strip used
        // to be drawn below the third row, a gap away from the row naming it.
        let (mut h, a, b) = harness();
        h.tree.retype(a, Layout::Stacked);
        let stack = h.tree.root;
        let c = h.tree.split(b, Layout::SplitV, Leaf::new("@3", "%3").with_title("tab-b")).unwrap();
        h.terms.ensure("%3", 5, 20);
        h.tree.retype(c, Layout::Tabbed);
        let group = h.tree.parent(c).unwrap();
        let third = h.tree.push_leaf(stack, Leaf::new("@4", "%4").with_title("gamma"));
        h.terms.ensure("%4", 5, 20);
        h.tree.focus(c);
        assert_eq!(h.tree.container(stack).unwrap().children, vec![a, group, third]);

        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        let row_of = |needle: &str| -> usize {
            out.lines()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing:\n{out}"))
        };
        // left, the group's own row, its strip, then the third pane's row.
        assert_eq!(row_of("left"), 0, "{out}");
        assert_eq!(row_of("tabbed (2)"), 1, "{out}");
        assert_eq!(row_of("tab-b"), 2, "the strip belongs under its own row:\n{out}");
        // Every header row is marked the same way: down is the one showing.
        let strip_line = out.lines().nth(2).unwrap();
        assert!(strip_line.contains("\u{25be} tab-b"), "the open tab: {strip_line:?}");
        assert!(strip_line.contains("\u{25b8} right"), "the other tab: {strip_line:?}");
        assert_eq!(row_of("gamma"), 3, "{out}");
        // And the strip hangs off the row that names it, on a guide.
        let strip = out.lines().nth(2).unwrap();
        assert!(strip.starts_with("\u{2514}\u{2500}"), "no guide in front of it: {strip:?}");

        // A group that is not the one on screen keeps its rows to itself, so
        // the list is only ever the chrome of what is showing.
        h.tree.focus(a);
        let closed = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        let row_in = |out: &str, needle: &str| -> usize {
            out.lines()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing:\n{out}"))
        };
        assert_eq!(row_in(&closed, "tabbed (2)"), 1, "{closed}");
        assert_eq!(row_in(&closed, "gamma"), 2, "the closed group left no gap:\n{closed}");
        assert!(!closed.contains("tab-b"), "a closed group drew its strip:\n{closed}");
        h.tree.focus(c);

        // A click on the strip picks that tab, not the row above or below it.
        let rects = h.tree.layout(Rect::new(0, 0, 80, 23));
        assert_eq!(
            crate::hit::hit_test(&h.tree, &rects, 4, 2),
            crate::hit::Hit::Tab { container: group, index: 0 }
        );
        assert_eq!(
            crate::hit::hit_test(&h.tree, &rects, 4, 3),
            crate::hit::Hit::Tab { container: stack, index: 2 }
        );
    }

    /// Three tabs in a row, the third one open, as a strip too narrow for all
    /// of them.
    fn three_tabs() -> Harness {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("alpha"));
        let b = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("beta")).unwrap();
        let c = tree.split(b, Layout::SplitH, Leaf::new("@3", "%3").with_title("gamma")).unwrap();
        tree.retype(a, Layout::Tabbed);
        tree.focus(c);
        let terms = Terms::new();
        for pane in ["%1", "%2", "%3"] {
            terms.ensure(pane, 22, 38);
        }
        Harness { tree, terms, selection: None }
    }

    #[test]
    fn a_long_question_keeps_its_answer_on_screen() {
        // The questions a guarded tmux command asks run past a hundred
        // columns. As one truncated line, the first thing cut was the `[y/N]`
        // telling the user how to answer it.
        let (h, _a, _b) = harness();
        let question = crate::guard::danger("kill-window", "ttree-tile", 4)
            .expect("kill-window is guarded")
            .question;
        assert!(question.len() > 80, "the case this is about: {question}");
        let out = draw_with(
            &h,
            Rect::new(0, 0, 80, 24),
            Mode::Normal,
            None,
            false,
            sidebar::Prefs { visible: false, ..sidebar::Prefs::default() },
            &[],
            None,
            Some(&question),
        );
        assert!(out.contains("[y/N]"), "no way to answer it:\n{out}");
        // Wrapped rather than cut: the last word of the question survives too.
        let last = question.split_whitespace().next_back().unwrap();
        assert!(out.contains(last), "the question was cut at {last:?}:\n{out}");
    }

    #[test]
    fn a_tab_scrolled_off_on_the_left_shows_its_tail() {
        // The strip scrolls to keep the open tab whole, so a tab before it
        // keeps only its last columns. Drawing its first columns there put a
        // marker and the start of a name where the end of another name
        // belonged, and every partly scrolled tab read as a different tab.
        let h = three_tabs();
        let root = h.tree.root;
        let line = Rect::new(0, 0, 12, 1);
        let spans = h.tree.tab_spans(root, line);
        assert_eq!(spans[0].width, 0, "alpha is scrolled off entirely: {spans:?}");
        assert_eq!((spans[1].x, spans[1].width), (0, 2), "beta keeps two columns: {spans:?}");

        let out = draw(&h, Rect::new(0, 0, 12, 10), Mode::Normal, None, false);
        let strip = out.lines().next().unwrap();
        assert!(strip.contains("\u{25be} gamma"), "the open tab is not whole: {strip:?}");
        let head: String = strip.chars().take(2).collect();
        assert_eq!(head, "ta", "a clipped tab drew its head where its tail belongs: {strip:?}");
    }

    #[test]
    fn a_wide_name_gets_the_columns_it_draws() {
        // Tabs are packed at the width of their own names and hit-tested by
        // it, so a name measured in chars rather than columns drew over the
        // separator and put its neighbour's columns inside its own hit box.
        let (mut tree, a) =
            Tree::with_leaf(Leaf::new("@1", "%1").with_title("\u{65e5}\u{672c}\u{8a9e}"));
        tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("beta")).unwrap();
        tree.retype(a, Layout::Tabbed);
        let terms = Terms::new();
        terms.ensure("%1", 22, 38);
        terms.ensure("%2", 22, 38);
        let h = Harness { tree, terms, selection: None };

        let spans = h.tree.tab_spans(h.tree.root, Rect::new(0, 0, 80, 1));
        // A marker, a space, and six columns of name.
        assert_eq!(spans[0].width, 8, "a CJK name is two columns per char");
        assert_eq!(spans[1].x, 11, "the next tab starts after the separator: {spans:?}");
        // Drawn, the name takes those same columns: the dump gives one char
        // per cell, so a wide char is followed by the empty cell it covers.
        let out = draw(&h, Rect::new(0, 0, 80, 10), Mode::Normal, None, false);
        let strip = out.lines().next().unwrap();
        let at = |col: usize| strip.chars().nth(col);
        assert_eq!(at(0), Some('\u{25b8}'), "{strip:?}");
        assert_eq!(at(2), Some('\u{65e5}'), "{strip:?}");
        assert_eq!(at(6), Some('\u{8a9e}'), "the name is drawn narrower than it is: {strip:?}");
        // The separator sits in its own three columns after the tab, and the
        // next tab starts where its span says.
        assert_eq!(at(9), Some('\u{b7}'), "the dot landed inside a tab: {strip:?}");
        assert_eq!(at(11), Some('\u{25be}'), "the next tab is not at its span: {strip:?}");
    }

    #[test]
    fn a_stack_inside_a_tab_opens_under_the_strip() {
        // The other nesting: only the tab on screen is opened out, so the
        // rows underneath can only belong to it.
        let (mut h, a, b) = harness();
        h.tree.retype(a, Layout::Tabbed);
        let c = h.tree.split(b, Layout::SplitV, Leaf::new("@3", "%3").with_title("deep")).unwrap();
        h.terms.ensure("%3", 5, 20);
        h.tree.retype(c, Layout::Stacked);
        h.tree.focus(c);

        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        let first = out.lines().next().unwrap();
        assert!(first.contains("left") && first.contains("stacked (2)"), "strip: {first}");
        // The stack is the second tab, so its rows sit in that tab's columns:
        // `▸ left` takes 0..6, the dot 6..9, so the tab starts at 9 and its
        // rows just inside that, not stranded under the first tab.
        let second = out.lines().nth(1).unwrap();
        let marker = second.chars().position(|ch| ch == '\u{25be}' || ch == '\u{25b8}').unwrap();
        assert_eq!(marker, 11, "the rows sit under the wrong tab: {second:?}");
        assert!(second.contains("right") && out.lines().nth(2).unwrap().contains("deep"), "{out}");

        // The tab that is not open keeps its rows to itself.
        h.tree.focus(a);
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        assert!(!out.lines().nth(1).unwrap().contains("right"), "{out}");
    }

    #[test]
    fn the_indent_counts_groups_not_splits() {
        let (mut h, a, b) = harness();
        let c = h.tree.split(b, Layout::SplitV, Leaf::new("@3", "%3")).unwrap();
        h.tree.retype(c, Layout::Stacked);
        let stack = h.tree.parent(c).unwrap();
        let area = Rect::new(0, 0, 80, 24);
        // A stack inside a plain split draws its own rows, the whole width,
        // and the rule that closes its header off.
        let lines = h.tree.header_lines(stack, area);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(matches!(lines[2].band, Band::Rule), "{lines:?}");
        assert!(lines.iter().all(|l| l.rect.x == 0 && l.rect.width == 80), "{lines:?}");
        assert!(
            h.tree.header_lines(h.tree.root, area).is_empty(),
            "a split has no header of its own"
        );

        // Inside a strip, the same rows are the group's, in the columns of the
        // tab that names them: the second of two, so the right half, indented.
        h.tree.retype(a, Layout::Tabbed);
        h.tree.focus(c);
        let lines = h.tree.header_lines(h.tree.root, area);
        assert!(matches!(lines[0].band, Band::Tabs { .. }), "{lines:?}");
        assert_eq!(lines[0].rect, Rect::new(0, 0, 80, 1));
        // `▸ left` is 0..6 and the dot 6..9, so the stack's tab starts at 9
        // and is as wide as its name; its rows sit just inside that.
        let nested: Vec<_> = lines[1..].iter().filter(|l| l.guide != Guide::None).collect();
        assert_eq!(nested.len(), 2, "{lines:?}");
        assert!(nested.iter().all(|l| l.rect.x == 11 && l.rect.width == 11), "{nested:?}");
        assert!(h.tree.header_hoisted(stack), "the stack's rows are the strip's now");
    }

    #[test]
    fn tabs_and_stacks_draw_their_headers() {
        let (mut h, a, b) = harness();
        h.tree.retype(a, Layout::Tabbed);
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        let first = out.lines().next().unwrap();
        assert!(first.contains("left") && first.contains("right"), "tab strip: {first}");

        h.tree.retype(b, Layout::Stacked);
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        let mut lines = out.lines();
        assert!(lines.next().unwrap().contains("left"));
        assert!(lines.next().unwrap().contains("right"));
    }

    #[test]
    fn a_drag_preview_names_what_will_happen() {
        let (h, a, b) = harness();
        let out = draw(
            &h,
            Rect::new(0, 0, 80, 24),
            Mode::Normal,
            Some(Drag::Pane { id: b, over: Some((a, Zone::Center)) }),
            false,
        );
        assert!(out.contains("join as tab"), "{out}");
        let out = draw(
            &h,
            Rect::new(0, 0, 80, 24),
            Mode::Normal,
            Some(Drag::Pane { id: b, over: Some((a, Zone::Bottom)) }),
            false,
        );
        assert!(out.contains("split below"), "{out}");
    }

    #[test]
    fn the_mode_is_always_visible_in_the_bar() {
        let (h, _a, _b) = harness();
        for (mode, want) in [
            (Mode::Normal, "NORMAL"),
            (Mode::Interactive, "INTERACT"),
            (Mode::Resize, "RESIZE"),
            (Mode::Prefix, "PREFIX"),
        ] {
            let out = draw(&h, Rect::new(0, 0, 80, 24), mode, None, false);
            let last = out.lines().last().unwrap();
            assert!(last.contains(want), "{mode:?} bar was {last}");
        }
    }

    #[test]
    fn the_mode_label_is_drawn_exactly_where_a_click_is_looked_for() {
        let (h, _a, _b) = harness();
        for mode in [Mode::Normal, Mode::Interactive, Mode::Resize, Mode::Prefix] {
            let out = draw(&h, Rect::new(0, 0, 100, 24), mode, None, false);
            let last: Vec<char> = out.lines().last().unwrap().chars().collect();
            let pill = mode_pill(Rect::new(0, 23, 100, 1), mode);
            let drawn: String =
                last[pill.x as usize..(pill.x + pill.width) as usize].iter().collect();
            assert_eq!(drawn, mode_label(mode), "{mode:?}");
            assert_eq!(pill.y, 23);
        }
        // A bar narrower than the label clips it rather than overflowing.
        assert_eq!(mode_pill(Rect::new(0, 0, 4, 1), Mode::Interactive).width, 4);
    }

    #[test]
    fn inside_a_pane_the_bar_says_how_to_get_out_with_the_real_prefix() {
        let (h, _a, _b) = harness();
        let out = draw(&h, Rect::new(0, 0, 100, 24), Mode::Interactive, None, false);
        let last = out.lines().last().unwrap();
        assert!(last.contains("C-b d"), "{last}");
    }

    fn with_sidebar(
        h: &Harness,
        view: sidebar::View,
        rows: &[sidebar::Row],
        sel: Option<usize>,
    ) -> String {
        let prefs = sidebar::Prefs { visible: true, width: 26, view, ..sidebar::Prefs::default() };
        draw_with(h, Rect::new(0, 0, 100, 24), Mode::Normal, None, false, prefs, rows, sel, None)
    }

    #[test]
    fn the_workspace_sidebar_shows_the_tree_beside_the_panes() {
        let (h, _a, _b) = harness();
        let rows = sidebar::workspace_rows(&h.tree);
        let sel = sidebar::workspace_selected(&h.tree, &rows);
        let out = with_sidebar(&h, sidebar::View::Workspace, &rows, sel);
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].starts_with(" Workspace"), "{}", lines[0]);
        assert!(lines[1].contains("splith (2)"), "{}", lines[1]);
        assert!(lines[2].contains("• left"), "{}", lines[2]);
        assert!(lines[3].contains("• right"), "{}", lines[3]);
        // The divider sits in column 25 and the panes start after it, so
        // every pane frame is to the right of the sidebar.
        for line in &lines[..lines.len() - 1] {
            let col: Vec<char> = line.chars().collect();
            assert_eq!(col[25], '█', "divider missing in {line:?}");
            assert!(!col[..25].contains(&'┌'), "a pane frame leaked into the sidebar: {line:?}");
        }
        assert_eq!(out.matches('┌').count(), 2, "both panes still drawn:\n{out}");
    }

    #[test]
    fn the_sessions_sidebar_marks_tiled_windows() {
        let (h, _a, _b) = harness();
        let sessions = sidebar::parse_server(
            "S$0\u{1f}ttree-tile\nS$1\u{1f}kairos\nW@1\u{1f}$0\u{1f}left\nW@9\u{1f}$1\u{1f}agent",
        );
        let tiled: std::collections::HashSet<String> = ["@1".to_string()].into();
        let rows = sidebar::session_rows(&sessions, "ttree-tile", &tiled, &Default::default());
        let out = with_sidebar(&h, sidebar::View::Sessions, &rows, Some(3));
        assert!(out.lines().next().unwrap().starts_with(" Sessions"));
        assert!(out.contains("@1 left ●"), "{out}");
        assert!(out.contains("@9 agent"), "{out}");
        assert!(!out.contains("@9 agent ●"), "an untiled window is not marked: {out}");
        // The bar explains what the keys mean in this view.
        assert!(out.lines().last().unwrap().contains("Enter import"));
    }

    #[test]
    fn a_filter_takes_the_place_of_the_sidebar_title() {
        use sidebar::View;
        assert_eq!(sidebar_title(View::Sessions, None, false), " Sessions ");
        assert_eq!(sidebar_title(View::Workspaces, None, false), " Workspaces ");
        // While typing, a cursor shows where the next letter goes, as in
        // ttree's own filter line.
        assert_eq!(sidebar_title(View::Sessions, Some("bui"), true), " /bui█");
        assert_eq!(sidebar_title(View::Workspace, Some(""), true), " /█");
        // Applied and no longer typing: still plainly on, so missing rows
        // are explained.
        assert_eq!(sidebar_title(View::Snapshots, Some("old"), false), " /old  Esc clears");
    }

    #[test]
    fn a_hidden_sidebar_gives_the_panes_the_whole_width() {
        let (h, a, _b) = harness();
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        assert_eq!(body_area(Rect::new(0, 0, 100, 24), &hidden), Rect::new(0, 0, 100, 23));
        let rects = h.tree.layout(body_area(Rect::new(0, 0, 100, 24), &hidden));
        assert_eq!(rects[a].x, 0);
    }

    #[test]
    fn a_terminal_too_narrow_for_both_drops_the_sidebar() {
        let prefs = sidebar::Prefs::default();
        let a = areas(Rect::new(0, 0, 30, 20), &prefs);
        assert!(a.sidebar.is_none(), "panes need the columns more than the tree does");
        assert_eq!(a.body.width, 30);
    }

    #[test]
    fn closing_asks_in_a_popup() {
        let (h, _a, _b) = harness();
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        let out = draw_with(
            &h,
            Rect::new(0, 0, 100, 24),
            Mode::Normal,
            None,
            false,
            hidden,
            &[],
            None,
            Some("Close left? This stops what is running in it."),
        );
        assert!(out.contains("Confirm"), "{out}");
        assert!(out.contains("[y/N]"), "{out}");
    }

    #[test]
    fn help_lists_the_bindings() {
        let (h, _a, _b) = harness();
        // On a wide terminal everything fits, in two columns.
        let out = draw(&h, Rect::new(0, 0, 120, 30), Mode::Normal, None, true);
        assert!(out.contains("focus left"), "{out}");
        assert!(out.contains("back to normal mode"), "{out}");
        assert!(out.contains("re-parent"), "{out}");
        // On a small one the most-used section still shows first.
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, true);
        assert!(out.contains("focus left"), "{out}");
    }

    #[test]
    fn a_tiny_terminal_still_renders_without_panicking() {
        // A one-cell terminal is not useful, but it must not crash: ratatui
        // panics on out-of-bounds rects, so this is a real risk.
        let (h, _a, _b) = harness();
        for (w, h_) in [(1u16, 1u16), (3, 2), (6, 3), (20, 4), (2, 20)] {
            let out = draw(&h, Rect::new(0, 0, w, h_), Mode::Normal, None, true);
            assert!(!out.is_empty());
        }
    }

    #[test]
    fn deep_nesting_renders_every_visible_leaf() {
        let (mut h, a, _b) = harness();
        let mut cur = a;
        for i in 0..4 {
            let layout = if i % 2 == 0 { Layout::SplitV } else { Layout::SplitH };
            cur = h
                .tree
                .split(
                    cur,
                    layout,
                    Leaf::new(format!("@{}", i + 10), format!("%{}", i + 10))
                        .with_title(format!("n{i}")),
                )
                .unwrap();
            h.terms.ensure(&format!("%{}", i + 10), 5, 10);
        }
        let out = draw(&h, Rect::new(0, 0, 120, 40), Mode::Normal, None, false);
        for i in 0..4 {
            assert!(out.contains(&format!("n{i}")), "n{i} missing from:\n{out}");
        }
    }

    #[test]
    fn truncation_keeps_labels_inside_their_space() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello", 5), "hello");
        assert_eq!(truncate("hello", 4), "hel…");
        assert_eq!(truncate("hello", 1), "…");
        assert_eq!(truncate("hello", 0), "");
        // Multi-byte characters must not be split mid-character.
        assert_eq!(truncate("héllo wörld", 6), "héllo…");
    }
}
