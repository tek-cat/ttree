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
        draw_node(frame, ctx, fx, ctx.tree.root, None);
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

/// The group a node is being drawn under, whose colour its frame takes.
#[derive(Clone, Copy)]
struct Body {
    group: NodeId,
}

fn draw_node(frame: &mut Frame, ctx: &RenderCtx, fx: &Animations, id: NodeId, body: Option<Body>) {
    let Some(rect) = ctx.rects.get(id).copied() else { return };
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    if ctx.tree.is_leaf(id) {
        draw_leaf(frame, ctx, fx, id, rect, body);
        return;
    }
    let Some(container) = ctx.tree.container(id) else { return };
    match container.layout {
        Layout::SplitH | Layout::SplitV => {
            for child in &container.children {
                draw_node(frame, ctx, fx, *child, body);
            }
        }
        Layout::Tabbed | Layout::Stacked => {
            // A group whose rows were folded into the list above it draws
            // none of its own here, and no box either: it is inside the box
            // of the group whose list names it, which is already drawn.
            let own = Body { group: id };
            let inner = if !ctx.tree.draws_box(id) {
                body.unwrap_or(own)
            } else {
                let lines = draw_header(frame, ctx, id, rect);
                draw_loop(frame, ctx, id, rect, &lines);
                own
            };
            if let Some(visible) = ctx.tree.visible_child(id) {
                draw_node(frame, ctx, fx, visible, Some(inner));
            }
        }
    }
    if ctx.tree.focused == id {
        outline_selection(frame, ctx, id, rect);
    }
}

/// Write one cell, whatever was there before.
///
/// The box is drawn in pieces by the group that owns it and by every pane
/// under it, so the later piece has to replace the earlier one outright: a
/// merged style would keep the dim of the header background under a line that
/// has since become the active colour.
fn put(frame: &mut Frame, x: u16, y: u16, glyph: &str, style: Style) {
    if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
        cell.reset();
        cell.set_symbol(glyph);
        cell.set_style(style);
    }
}

const UP: u8 = 1;
const DOWN: u8 = 2;
const LEFT: u8 = 4;
const RIGHT: u8 = 8;

/// Which ways a line-drawing glyph reaches out of its cell.
fn arms_of(glyph: &str) -> u8 {
    match glyph {
        "\u{2502}" => UP | DOWN,
        "\u{2500}" | "\u{2501}" => LEFT | RIGHT,
        "\u{250c}" => DOWN | RIGHT,
        "\u{2510}" => DOWN | LEFT,
        "\u{2514}" | "\u{2515}" => UP | RIGHT,
        "\u{2518}" => UP | LEFT,
        "\u{251c}" | "\u{251d}" => UP | DOWN | RIGHT,
        "\u{2524}" => UP | DOWN | LEFT,
        "\u{252c}" => DOWN | LEFT | RIGHT,
        "\u{2534}" => UP | LEFT | RIGHT,
        "\u{253c}" => UP | DOWN | LEFT | RIGHT,
        "\u{2575}" => UP,
        "\u{2577}" => DOWN,
        "\u{2574}" => LEFT,
        "\u{2576}" => RIGHT,
        _ => 0,
    }
}

fn glyph_of(arms: u8) -> &'static str {
    match arms {
        a if a == UP | DOWN => "\u{2502}",
        a if a == LEFT | RIGHT => "\u{2500}",
        a if a == DOWN | RIGHT => "\u{250c}",
        a if a == DOWN | LEFT => "\u{2510}",
        a if a == UP | RIGHT => "\u{2514}",
        a if a == UP | LEFT => "\u{2518}",
        a if a == UP | DOWN | RIGHT => "\u{251c}",
        a if a == UP | DOWN | LEFT => "\u{2524}",
        a if a == DOWN | LEFT | RIGHT => "\u{252c}",
        a if a == UP | LEFT | RIGHT => "\u{2534}",
        a if a == UP | DOWN | LEFT | RIGHT => "\u{253c}",
        UP => "\u{2575}",
        DOWN => "\u{2577}",
        LEFT => "\u{2574}",
        RIGHT => "\u{2576}",
        _ => " ",
    }
}

/// Add a piece of line to a cell, joining whatever line is already there.
///
/// Two lines meeting in one cell are drawn by different nodes (the group's box
/// and the pane's edge, or two neighbours), so each says only which ways it
/// goes and the junction is whatever their union is: a pane's top edge
/// meeting the box's side is `\u{251c}` without either of them knowing.
fn join(frame: &mut Frame, x: u16, y: u16, arms: u8, style: Style) {
    let have = frame.buffer_mut().cell((x, y)).map_or(0, |cell| arms_of(cell.symbol()));
    put(frame, x, y, glyph_of(have | arms), style);
}

/// Whether the line in the cell above comes down into this one.
fn reaches_down(frame: &mut Frame, x: u16, y: u16) -> bool {
    y > 0
        && frame
            .buffer_mut()
            .cell((x, y - 1))
            .is_some_and(|cell| arms_of(cell.symbol()) & DOWN != 0)
}

/// A group's box: the right side, which climbs to the row that is open and
/// turns into it, and, when the box is its one pane's frame,
/// the left side and the bottom.
///
/// The right side begins at that row rather than at the top, so the rows
/// above it are outside the loop and the ones below it inside, and moving
/// along a stack moves the loop with it. A group opening onto a split stops
/// at its header: every pane under it is a box of its own, and the first ones
/// take the box's sides up into their top edges.
fn draw_loop(
    frame: &mut Frame,
    ctx: &RenderCtx,
    id: NodeId,
    rect: Rect,
    lines: &[tree::HeaderLine],
) {
    if rect.width < 2 || rect.height == 0 {
        return;
    }
    let style = stroke_style(ctx, id);
    let right = rect.right() - 1;
    let bottom = rect.bottom() - 1;
    let body_top = rect.y.saturating_add(ctx.tree.header_height(id, rect));
    let merged = ctx.tree.merges_top(id);
    let open = open_line(ctx.tree, id, lines);
    if let Some(line) = open {
        draw_open_line(frame, ctx, line, right);
        let end = if merged { bottom } else { body_top };
        let top = line.rect.y;
        if top < end {
            let up = if reaches_down(frame, right, top) { UP } else { 0 };
            join(frame, right, top, LEFT | DOWN | up, style);
            for y in top + 1..end {
                join(frame, right, y, UP | DOWN, style);
            }
        }
    }
    if !merged || bottom <= rect.y {
        return;
    }
    let below = lines.iter().map(|line| line.rect.y.saturating_add(1)).max().unwrap_or(rect.y);
    for y in below..bottom {
        join(frame, rect.x, y, UP | DOWN, style);
    }
    join(frame, rect.x, bottom, UP | RIGHT, style);
    for x in rect.x + 1..right {
        put(frame, x, bottom, "\u{2500}", style);
    }
    join(frame, right, bottom, UP | LEFT, style);
}

/// The row the loop turns into: the open row of the deepest group this one
/// opens out into, which names what the body shows, unless that row hangs
/// under a strip. The lists under a strip sit side by side, so a line from a
/// row in one of them out to the box's side would run through the others;
/// the loop meets the strip instead, and the open row is its name at full
/// strength.
fn open_line(tree: &Tree, id: NodeId, lines: &[tree::HeaderLine]) -> Option<tree::HeaderLine> {
    let end = tree.chain_end(id);
    let deepest = if end == id { id } else { tree.parent(end)? };
    let row = lines
        .iter()
        .copied()
        .find(|line| band_group(line.band) == deepest && row_shown(tree, *line))?;
    // The outermost strip between this group and the open row, if any.
    let mut strip = None;
    let mut cur = deepest;
    while cur != id {
        let Some(parent) = tree.parent(cur) else { break };
        if let Some(line) = lines.iter().find(|l| l.band == Band::Tabs { group: parent }) {
            strip = Some(*line);
        }
        cur = parent;
    }
    Some(strip.unwrap_or(row))
}

/// The line from the end of the open row's text to the box's right side,
/// where the box's right side turns into it. No arrow: the open row is the
/// name at full strength, and the line reaching it is what says it is open.
fn draw_open_line(frame: &mut Frame, ctx: &RenderCtx, line: tree::HeaderLine, right: u16) {
    let style = header_stroke_style(ctx, band_group(line.band));
    let end = match line.band {
        Band::Title { group, index } => {
            let label = stack_label(ctx.tree, group, index);
            let room = usize::from(line.rect.width.saturating_sub(3));
            line.rect.x.saturating_add(u16::try_from(columns(&truncate(&label, room))).unwrap_or(0))
        }
        Band::Tabs { group } => {
            let spans = ctx.tree.tab_spans(group, line.rect);
            spans.iter().rfind(|span| span.width > 0).map_or(line.rect.x, |span| span.right())
        }
    };
    // A space after the name, when there is room for one and some line.
    let start = if end.saturating_add(2) < right { end.saturating_add(1) } else { end };
    for x in start..right {
        put(frame, x, line.rect.y, "\u{2500}", style);
    }
}

/// The box is one line, so focus anywhere inside the group lights all of it.
fn stroke_style(ctx: &RenderCtx, group: NodeId) -> Style {
    if on_focus_path(ctx.tree, group) {
        Style::default().fg(ctx.theme.active)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

/// Outline a selected container in the active color, over the frames already
/// drawn inside it. Only box-drawing cells on its edge change, so titles and
/// content stay as they were and the panes inside still read as unfocused.
fn outline_selection(frame: &mut Frame, ctx: &RenderCtx, id: NodeId, rect: Rect) {
    let header = ctx.tree.header_height(id, rect);
    let x = rect.x;
    let body = Rect::new(
        x,
        rect.y.saturating_add(header),
        rect.right().saturating_sub(x),
        rect.height.saturating_sub(header),
    );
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
            if cell.symbol().chars().next().is_some_and(|c| ('\u{2500}'..='\u{257f}').contains(&c))
            {
                cell.set_fg(ctx.theme.active);
            }
        }
    }
}

/// A tab or stack title's style. A selected group shows its other titles the
/// way the sidebar shows a selected row, beside its outline.
fn title_style(ctx: &RenderCtx, group: NodeId, shown: bool, focused_group: bool) -> Style {
    let base = Style::default();
    // No bold anywhere in a header: the open row is the one at full
    // strength, and a bold name on every open row, focused or not, made each
    // level of nesting shout.
    if shown && focused_group {
        // The one row the keys are going to: the only coloured name in here.
        base.fg(ctx.theme.active)
    } else if shown {
        base.fg(ctx.theme.bar_fg)
    } else if ctx.tree.focused == group {
        base.fg(ctx.theme.active)
    } else {
        // Faint rather than a grey of our own: the header's colors are the
        // user's tmux status colors, and a fixed grey fights half of them.
        base.fg(ctx.theme.bar_fg).add_modifier(Modifier::DIM)
    }
}

/// The header's quiet tone, for the structure that is not the stroke itself:
/// the line joining two tabs.
fn faint(ctx: &RenderCtx) -> Style {
    Style::default().fg(ctx.theme.bar_fg).add_modifier(Modifier::DIM)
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

fn draw_leaf(
    frame: &mut Frame,
    ctx: &RenderCtx,
    fx: &Animations,
    id: NodeId,
    rect: Rect,
    body: Option<Body>,
) {
    let Some(leaf) = ctx.tree.leaf(id) else { return };
    // The selection itself, so the panes inside a selected container are drawn
    // unfocused and the container's outline is what stands out.
    let focused = ctx.tree.focused == id;
    let dragging = matches!(ctx.drag, Some(Drag::Pane { id: dragged, .. }) if dragged == id);

    let border_style = if focused {
        Style::default().fg(ctx.theme.active).add_modifier(Modifier::BOLD)
    } else if dragging {
        Style::default().fg(ctx.theme.icon)
    } else if body.is_some_and(|b| on_focus_path(ctx.tree, b.group)) {
        // This pane's edges are part of the group's one stroke, so they take
        // its colour; only the bold says which pane has the keys.
        Style::default().fg(ctx.theme.active)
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
    title.push_str(leaf_name(leaf));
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

    let label = truncate(&title, rect.width.saturating_sub(2) as usize);
    let label_style = if focused {
        Style::default().fg(ctx.theme.active).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    match body {
        // A pane outside every group keeps its own square box: nothing wraps
        // it, so there is no stroke to give its left and its bottom to.
        None => {
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(Span::styled(label, label_style));
            frame.render_widget(block, rect);
        }
        Some(_) => {
            // A pane a group's list opens onto has that list's last row for
            // its top edge, and the row already names it, so only what the
            // title adds to the name is drawn there.
            let merged = ctx
                .tree
                .parent(id)
                .is_some_and(|p| ctx.tree.container(p).is_some_and(|c| c.layout.is_group()));
            if merged {
                let extra = title.trim().strip_prefix(leaf_name(leaf)).unwrap_or("").trim();
                draw_merged_note(frame, rect, extra, label_style);
            }
            let title_x = body.map_or(rect.x + 1, |b| nested_title_x(ctx, b.group, rect));
            draw_body_frame(frame, rect, merged, border_style, &label, label_style, title_x);
        }
    }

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
    {
        let images = ctx.terms.images();
        crate::graphics::recolor(frame.buffer_mut(), content, |id| images.id(&leaf.pane, id));
    }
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

/// What a pane's title calls it.
fn leaf_name(leaf: &tree::Leaf) -> &str {
    if !leaf.title.is_empty() {
        &leaf.title
    } else if !leaf.window.is_empty() {
        &leaf.window
    } else {
        "pane"
    }
}

/// What a pane's title adds to its name (tmux panes, history, paused), put at
/// the right end of the row it shares with the list, before the box's corner.
fn draw_merged_note(frame: &mut Frame, rect: Rect, extra: &str, style: Style) {
    if extra.is_empty() {
        return;
    }
    let note = format!(" {extra} ");
    let room = usize::from(rect.width.saturating_sub(8));
    let shown = truncate(&note, room);
    let width = u16::try_from(columns(&shown)).unwrap_or(0);
    if width == 0 {
        return;
    }
    let x = rect.right().saturating_sub(2).saturating_sub(width);
    frame.render_widget(Paragraph::new(shown).style(style), Rect::new(x, rect.y, width, 1));
}

/// A pane's frame inside a group: a whole box of its own, as a pane outside
/// any group has, so two panes meeting draw both their edges and the line
/// breaks between them.
///
/// Every piece is joined into what is already in its cell, which only
/// matters where a pane meets the group's header: a pane directly under it
/// takes the box's sides into its top edge (`\u{251c}`, `\u{2524}`). A pane
/// whose top is the header's open row draws no top edge at all, since that
/// row already names it, and its left side and bottom are the box's.
/// Where the title of a pane inside `group` starts: one level in, so a pane
/// reads as inside the row that names its group. At the box's own corner, a
/// pane at the group's left edge was titled left of that name, a level up
/// from where it belongs.
///
/// Every pane in a group takes the same indent from its own corner, so two
/// side by side read alike, and a pane at the group's left edge is also kept
/// one indent in from the name on the group's open row, however deep that
/// row is nested.
fn nested_title_x(ctx: &RenderCtx, group: NodeId, rect: Rect) -> u16 {
    let corner = rect.x + 1;
    let own = corner + 1 + tree::HEADER_INDENT;
    let Some(grect) = ctx.rects.get(group).copied() else { return own };
    let lines = ctx.tree.header_lines(group, grect);
    let Some(open) = open_line(ctx.tree, group, &lines) else { return own };
    // The row's text is a space and then the name; a title is a space and
    // then the name too, so the two spaces line up one indent apart.
    let wanted = open.rect.x.saturating_add(tree::HEADER_INDENT).max(own);
    // Never so far in that the name has no room left.
    let limit = rect.right().saturating_sub(rect.width / 2);
    wanted.min(limit).max(corner)
}

fn draw_body_frame(
    frame: &mut Frame,
    rect: Rect,
    merged: bool,
    edge: Style,
    title: &str,
    title_style: Style,
    title_x: u16,
) {
    if rect.width < 2 || rect.height < 2 {
        return;
    }
    let right = rect.right() - 1;
    let bottom = rect.bottom() - 1;
    if !merged {
        let up = |frame: &mut Frame, x: u16| if reaches_down(frame, x, rect.y) { UP } else { 0 };
        let left_up = up(frame, rect.x);
        join(frame, rect.x, rect.y, RIGHT | DOWN | left_up, edge);
        for x in rect.x + 1..right {
            put(frame, x, rect.y, "\u{2500}", edge);
        }
        let right_up = up(frame, right);
        join(frame, right, rect.y, LEFT | DOWN | right_up, edge);
        // A title at the corner starts where the content under it starts;
        // inside a group it starts one level in from its group's name
        // (`nested_title_x`), with the edge running on up to it.
        let room = usize::from(right.saturating_sub(title_x));
        let shown = truncate(title, room);
        let width = u16::try_from(columns(&shown)).unwrap_or(u16::MAX);
        if width > 0 {
            let at = Rect::new(title_x, rect.y, width, 1);
            frame.render_widget(Paragraph::new(shown).style(title_style), at);
        }
    }
    for y in rect.y + 1..bottom {
        join(frame, rect.x, y, UP | DOWN, edge);
        join(frame, right, y, UP | DOWN, edge);
    }
    join(frame, rect.x, bottom, UP | RIGHT, edge);
    for x in rect.x + 1..right {
        put(frame, x, bottom, "\u{2500}", edge);
    }
    join(frame, right, bottom, UP | LEFT, edge);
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
fn draw_header(
    frame: &mut Frame,
    ctx: &RenderCtx,
    id: NodeId,
    rect: Rect,
) -> Vec<tree::HeaderLine> {
    let height = ctx.tree.header_extent(id, rect);
    if height == 0 {
        return Vec::new();
    }
    let stroke = rect.x;
    let header = Rect::new(stroke, rect.y, rect.right().saturating_sub(stroke), height);
    let lines: Vec<tree::HeaderLine> = ctx
        .tree
        .header_lines(id, rect)
        .into_iter()
        .filter(|line| line.rect.y < header.bottom())
        .collect();
    let open = open_line(ctx.tree, id, &lines);
    draw_trunks(frame, ctx, id, stroke, &lines);
    for line in &lines {
        if line.rect.width == 0 {
            continue;
        }
        draw_row_stroke(frame, ctx, *line);
        match line.band {
            Band::Tabs { group } => draw_tab_row(frame, ctx, group, line.rect),
            Band::Title { group, index } => {
                draw_stack_row(frame, ctx, group, index, *line, open == Some(*line));
            }
        }
    }
    lines
}

/// Which group a header row belongs to.
fn band_group(band: Band) -> NodeId {
    match band {
        Band::Tabs { group } | Band::Title { group, .. } => group,
    }
}

/// Whether a row is the one its group is showing, the one whose name is not
/// faint.
fn row_shown(tree: &Tree, line: tree::HeaderLine) -> bool {
    match line.band {
        Band::Tabs { .. } => true,
        Band::Title { group, index } => tree
            .container(group)
            .and_then(|c| c.children.get(index).copied())
            .is_some_and(|child| tree.shows(group, child)),
    }
}

/// The lengths of line that carry a group's own rows past the rows nested
/// under them, and the outermost group's past the whole list into its body.
///
/// Without them a list of three levels reads as rows that happen to be
/// indented: the branch in front of a nested row has to hang off something.
fn draw_trunks(
    frame: &mut Frame,
    ctx: &RenderCtx,
    id: NodeId,
    stroke: u16,
    lines: &[tree::HeaderLine],
) {
    for (index, line) in lines.iter().enumerate() {
        let group = band_group(line.band);
        let Some(above) = lines[..index].iter().rposition(|l| band_group(l.band) == group) else {
            continue;
        };
        let style = header_stroke_style(ctx, group);
        for between in &lines[above + 1..index] {
            put(frame, line.stroke, between.rect.y, "\u{2502}", style);
        }
    }
    // This group's line does not stop at its last row: it turns the corner
    // into the body, so it is drawn through whatever is nested below it.
    let Some(last) = lines.iter().rposition(|l| band_group(l.band) == id) else { return };
    let style = header_stroke_style(ctx, id);
    for line in &lines[last + 1..] {
        put(frame, stroke, line.rect.y, "\u{2502}", style);
    }
}

/// The branch a row hangs on, and the line that carries the eye into its name.
fn draw_row_stroke(frame: &mut Frame, ctx: &RenderCtx, line: tree::HeaderLine) {
    let style = header_stroke_style(ctx, band_group(line.band));
    // A box opening right under another group's header takes that header's
    // line into its corner, as a pane there does.
    let joined = reaches_down(frame, line.stroke, line.rect.y);
    // Light throughout: the open row is marked by its name's strength, and a
    // heavy branch in front of it read as a bold line.
    let glyph = match line.guide {
        Guide::Corner if joined => "\u{251c}",
        Guide::Corner => "\u{250c}",
        Guide::Branch => "\u{251c}",
        Guide::End => "\u{2514}",
    };
    put(frame, line.stroke, line.rect.y, glyph, style);
    put(frame, line.stroke.saturating_add(1), line.rect.y, "\u{2500}", style);
}

/// The stroke where it passes through the header: the same rule as everywhere
/// else.
fn header_stroke_style(ctx: &RenderCtx, group: NodeId) -> Style {
    let base = Style::default();
    if on_focus_path(ctx.tree, group) {
        base.fg(ctx.theme.active)
    } else {
        base.fg(ctx.theme.bar_fg).add_modifier(Modifier::DIM)
    }
}

/// One tabbed container's strip: its tabs packed from the left and joined by
/// the line they hang on, rather than stretched to equal shares of the width.
fn draw_tab_row(frame: &mut Frame, ctx: &RenderCtx, group: NodeId, line: Rect) {
    let Some(container) = ctx.tree.container(group) else { return };
    let focused_group = on_focus_path(ctx.tree, group);
    let tabs = ctx.tree.tab_layout(group, line);
    for (index, (span, name)) in tabs.iter().enumerate() {
        let Some(child) = container.children.get(index).copied() else { continue };
        if span.width == 0 {
            continue;
        }
        let shown = ctx.tree.shows(group, child);
        let label = format!(" {name}");
        // A tab the strip has scrolled off on its left keeps its tail columns,
        // so it has to show its tail: its head there reads as a whole tab that
        // is not the one being pointed at.
        let width = usize::from(span.width);
        let text = if span.x == line.x && columns(&label) > width {
            tail(&label, width)
        } else {
            truncate(&label, width)
        };
        let style = title_style(ctx, group, shown, focused_group);
        frame.render_widget(Paragraph::new(text).style(style), *span);
    }
    // The joins belong to neither tab, which is also why a click on one picks
    // nothing: a space and the line on to the next tab. No arrow on either
    // side of a name: the one after it said what the marker before it did,
    // and the marker said what the name's own strength does. A join the
    // scroll cut part way keeps its tail, as a cut tab does.
    for (join, cut) in ctx.tree.tab_joins(group, line) {
        for column in 0..join.width {
            let glyph = if cut + column == 0 { " " } else { "\u{2500}" };
            put(frame, join.x + column, line.y, glyph, faint(ctx));
        }
    }
}

/// One row of a stacked container's list: the child it names, and whether that
/// is the one on screen. The stroke in front of it is what marks the open row
/// now, so nothing here is filled and no accent bar takes a column.
fn draw_stack_row(
    frame: &mut Frame,
    ctx: &RenderCtx,
    group: NodeId,
    index: usize,
    line: crate::tree::HeaderLine,
    open: bool,
) {
    let Some(container) = ctx.tree.container(group) else { return };
    let Some(child) = container.children.get(index).copied() else { return };
    let selected = ctx.tree.shows(group, child);
    let label = stack_label(ctx.tree, group, index);
    // The row the loop turns into leaves room for the line after it.
    let room = if open { line.rect.width.saturating_sub(3) } else { line.rect.width };
    frame.render_widget(
        Paragraph::new(truncate(&label, usize::from(room))).style(title_style(
            ctx,
            group,
            selected,
            on_focus_path(ctx.tree, group),
        )),
        line.rect,
    );
}

/// A stack row's text: a space off the branch, and the name of the child it
/// stands for. There is no marker in front of it any more: the open row is
/// the name at full strength, with the loop's line running into it.
fn stack_label(tree: &Tree, group: NodeId, index: usize) -> String {
    let Some(child) = tree.container(group).and_then(|c| c.children.get(index).copied()) else {
        return String::new();
    };
    format!(" {}", tree.node_label(child))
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
/// showed the start of a name where the end of another name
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
        // The strip is the top of the box and of the pane, so the pane's own
        // lines are the box's right side, and the open tab is its title.
        let (corner_at, side, bottom_right, open_tab, hidden_tab) =
            ((0, 0), (79, 5), (79, 22), (13, 0), (3, 0));

        let pane = render_to(&h, area, Mode::Normal, None, false, hidden.clone(), &[], None, None);
        let edge = cell(&pane, side.0, side.1);
        assert_eq!(edge.symbol(), "│");
        assert_eq!(edge.fg, theme.active);
        assert!(edge.modifier.contains(Modifier::BOLD), "a focused pane's frame is bold");
        assert_eq!(cell(&pane, open_tab.0, open_tab.1).symbol(), "r");
        assert_eq!(cell(&pane, open_tab.0, open_tab.1).fg, theme.active);
        // A tab that is not the one showing has no marker in front of it,
        // only a space off the line, and its name is faint.
        assert_eq!(cell(&pane, hidden_tab.0 - 1, hidden_tab.1).symbol(), " ");
        assert_eq!(cell(&pane, hidden_tab.0, hidden_tab.1).symbol(), "l");
        assert_eq!(cell(&pane, hidden_tab.0, hidden_tab.1).fg, theme.bar_fg);
        assert!(cell(&pane, hidden_tab.0, hidden_tab.1).modifier.contains(Modifier::DIM));

        h.tree.focus(h.tree.root);
        let group = render_to(&h, area, Mode::Normal, None, false, hidden.clone(), &[], None, None);
        let corner = cell(&group, corner_at.0, corner_at.1);
        assert_eq!(corner.symbol(), "┌");
        assert_eq!(corner.fg, theme.active, "the outline is in the active color");
        assert!(!corner.modifier.contains(Modifier::BOLD), "but not as loud as a focused pane");
        assert_eq!(cell(&group, bottom_right.0, bottom_right.1).symbol(), "┘");
        assert_eq!(cell(&group, bottom_right.0, bottom_right.1).fg, theme.active);
        let edge = cell(&group, side.0, side.1);
        assert!(!edge.modifier.contains(Modifier::BOLD), "the pane inside is unfocused");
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
        let name_column = |needle: &str| -> usize {
            let line = out
                .lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing:\n{out}"));
            line[..line.find(needle).unwrap()].chars().count()
        };
        // Every row's text (a space, then the name) starts two columns past
        // the branch it hangs on, and a nested level's branch sits where its
        // parent row's text began, so the two lists never read as one.
        assert_eq!(name_column("left"), 3, "{out}");
        assert_eq!(name_column("stacked (2)"), 3, "{out}");
        assert_eq!(name_column("right"), 5, "{out}");
        assert_eq!(name_column("deep"), 5, "{out}");
    }

    #[test]
    fn a_header_has_no_background_of_its_own() {
        // The header is lines and names on the terminal's own background: a
        // filled band stood apart from the box under it, and ended a cell
        // short of the box's corner.
        let (mut h, a, _b) = harness();
        h.tree.retype(a, Layout::Stacked);
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        let area = Rect::new(0, 0, 40, 8);
        let terminal = render_to(&h, area, Mode::Normal, None, false, hidden, &[], None, None);
        let buffer = terminal.backend().buffer();
        for y in 0..2 {
            for x in 0..area.width {
                assert_eq!(buffer[(x, y)].bg, Color::Reset, "cell {x},{y} has a background");
            }
        }
    }

    #[test]
    fn a_pane_in_a_group_is_titled_inside_the_row_that_names_the_group() {
        // A stack holding a pane and a vertical split. Both panes in the
        // split are titled one indent in from `splitv (2)`, the row that
        // names their group: at their box's corner they sat left of it,
        // reading as a level up.
        let (mut h, a, b) = harness();
        h.tree.retype(a, Layout::Stacked);
        let c = h.tree.split(b, Layout::SplitV, Leaf::new("@3", "%3").with_title("fish")).unwrap();
        h.terms.ensure("%3", 5, 20);
        h.tree.focus(c);
        let out = picture(&h, 60, 16);
        let col = |name: &str| {
            out.lines().find_map(|l| l.find(name).map(|i| l[..i].chars().count())).unwrap()
        };
        let group = col("splitv (2)");
        assert_eq!(col("right"), group + usize::from(tree::HEADER_INDENT), "{out}");
        assert_eq!(col("fish"), group + usize::from(tree::HEADER_INDENT), "{out}");
        assert!(
            out.lines().any(|l| l.starts_with("┌─── fish ─")),
            "the edge runs up to it:\n{out}"
        );
    }

    #[test]
    fn an_open_tabbed_group_in_a_stack_is_its_strip() {
        // A stack of three whose middle child is a tabbed pair. The open
        // pair's row is its strip: no row naming the group with the strip hung
        // under it on a branch of its own, and nothing indented.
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

        let out = picture(&h, 80, 5);
        let rows: Vec<&str> = out.lines().collect();
        assert_eq!(rows[0], "┌─ left", "{out}");
        assert!(
            rows[1].starts_with("├─ right ──── tab-b ──") && rows[1].ends_with('┐'),
            "the strip is the group's row:\n{out}"
        );
        assert_eq!(rows[2], format!("├─ gamma{}│", " ".repeat(71)), "{out}");
        assert!(!out.contains("tabbed (2)"), "the group's name row came back:\n{out}");

        // Closed, the strip stays, with nothing in it marked open: the list is
        // the same rows whichever of them is open, and every name in a closed
        // strip is faint.
        h.tree.focus(a);
        let closed = picture(&h, 80, 5);
        let rows: Vec<&str> = closed.lines().collect();
        assert_eq!(rows[0].trim_end_matches(['─', '┐', ' ']), "┌─ left", "{closed}");
        assert!(rows[1].starts_with("├─ right ──── tab-b "), "{closed}");
        assert!(rows[2].starts_with("├─ gamma"), "{closed}");
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        let area = Rect::new(0, 0, 80, 6);
        let term = render_to(&h, area, Mode::Normal, None, false, hidden, &[], None, None);
        for x in [3, 13] {
            let cell = &term.backend().buffer()[(x, 1)];
            assert!(cell.modifier.contains(Modifier::DIM), "a closed strip marked a tab open");
        }
        h.tree.focus(c);

        // A click on the strip picks that tab, and the rows around it are the
        // stack's.
        let rects = h.tree.layout(Rect::new(0, 0, 80, 23));
        assert_eq!(
            crate::hit::hit_test(&h.tree, &rects, 4, 1),
            crate::hit::Hit::Tab { container: group, index: 0 }
        );
        assert_eq!(
            crate::hit::hit_test(&h.tree, &rects, 4, 2),
            crate::hit::Hit::Tab { container: stack, index: 2 }
        );
    }

    #[test]
    fn closed_groups_in_a_stack_are_expanded_too() {
        // `left`, a tabbed pair, a stack of two, and `gamma`, with `left` open:
        // every group shows its rows, and nothing inside a closed one is
        // marked open.
        let (mut tree, left) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("left"));
        let right =
            tree.split(left, Layout::SplitV, Leaf::new("@2", "%2").with_title("right")).unwrap();
        let claude =
            tree.split(right, Layout::SplitV, Leaf::new("@4", "%4").with_title("claude")).unwrap();
        let gamma =
            tree.split(claude, Layout::SplitV, Leaf::new("@6", "%6").with_title("gamma")).unwrap();
        tree.retype(left, Layout::Stacked);
        tree.split(right, Layout::SplitH, Leaf::new("@3", "%3").with_title("tab-b")).unwrap();
        tree.retype(right, Layout::Tabbed);
        let htop =
            tree.split(claude, Layout::SplitH, Leaf::new("@5", "%5").with_title("htop")).unwrap();
        tree.retype(claude, Layout::Stacked);
        let agents = tree.parent(claude).unwrap();
        tree.set_name(agents, "agents");
        tree.focus(left);
        let panes = ["%1", "%2", "%3", "%4", "%5", "%6"];
        let mut h = Harness { tree, terms: terms_for(&panes), selection: None };
        let out = picture(&h, 40, 8);
        let rows: Vec<&str> = out.lines().collect();
        assert!(rows[0].starts_with("┌─ left ──") && rows[0].ends_with('┐'), "{out}");
        assert_eq!(rows[1], format!("├─ right ──── tab-b{}│", " ".repeat(20)), "{out}");
        assert!(rows[2].starts_with("├─ agents (2) "), "{out}");
        assert!(rows[3].starts_with("│ ├─ claude "), "{out}");
        assert!(rows[4].starts_with("│ └─ htop "), "{out}");
        assert!(rows[5].starts_with("├─ gamma "), "{out}");
        assert!(rows[7].starts_with('└'), "{out}");

        // Moving the open row does not change how many rows there are, so the
        // pane under them keeps its size.
        let area = Rect::new(0, 0, 40, 12);
        let before = h.tree.layout(area)[left];
        h.tree.focus(htop);
        assert_eq!(h.tree.layout(area)[htop], before);
        h.tree.focus(gamma);
        assert_eq!(h.tree.layout(area)[gamma], before);

        // A tab inside a closed group is one click away.
        h.tree.focus(left);
        let rects = h.tree.layout(Rect::new(0, 0, 40, 12));
        let tabs = h.tree.parent(right).unwrap();
        assert_eq!(
            crate::hit::hit_test(&h.tree, &rects, 16, 1),
            crate::hit::Hit::Tab { container: tabs, index: 1 }
        );
        assert_eq!(
            crate::hit::hit_test(&h.tree, &rects, 6, 4),
            crate::hit::Hit::Tab { container: agents, index: 1 }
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
        // keeps only its last columns. Drawing its first columns there put
        // the start of a name where the end of another name belonged, and
        // every partly scrolled tab read as a different tab.
        let h = three_tabs();
        let root = h.tree.root;
        let line = Rect::new(0, 0, 14, 1);
        let spans = h.tree.tab_spans(root, line);
        assert_eq!(spans[0].width, 0, "alpha is scrolled off entirely: {spans:?}");
        assert_eq!((spans[1].x, spans[1].width), (0, 3), "beta keeps three columns: {spans:?}");

        // Drawn, the strip is the row's text, so it starts two columns past
        // the branch the row hangs on and stops before the corner: a terminal
        // of 17 gives it the 14 the spans above were measured against.
        let out = draw(&h, Rect::new(0, 0, 17, 10), Mode::Normal, None, false);
        let strip = out.lines().next().unwrap();
        let text: String = strip.chars().skip(2).take(14).collect();
        // `eta`, not `be`: a clipped tab draws its tail where its tail belongs,
        // and the open tab after the join is whole.
        assert_eq!(text, "eta \u{2500}\u{2500}\u{2500}\u{2500} gamma", "{strip:?}");
    }

    #[test]
    fn a_join_scrolled_off_on_the_left_shows_its_tail() {
        // `alpha`, `beta` and an open `gamma` need 27 columns; in 10 the strip
        // scrolls by 17, which cuts the join after `beta` one column in. The
        // rest of it (`────`) is still on screen in front of `gamma`, as a
        // partly scrolled tab keeps its tail.
        let h = three_tabs();
        let line = Rect::new(0, 0, 10, 1);
        let spans = h.tree.tab_spans(h.tree.root, line);
        assert_eq!((spans[2].x, spans[2].width), (4, 6), "{spans:?}");
        // The strip starts two columns in and stops before the corner.
        let out = draw(&h, Rect::new(0, 0, 13, 10), Mode::Normal, None, false);
        let strip = out.lines().next().unwrap();
        let text: String = strip.chars().skip(2).take(10).collect();
        assert_eq!(text, "\u{2500}\u{2500}\u{2500}\u{2500} gamma", "{strip:?}");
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
        // A space and six columns of name.
        assert_eq!(spans[0].width, 7, "a CJK name is two columns per char");
        assert_eq!(spans[1].x, 12, "the next tab starts after the join: {spans:?}");
        // Drawn, the name takes those same columns: the dump gives one char
        // per cell, so a wide char is followed by the empty cell it covers.
        let out = draw(&h, Rect::new(0, 0, 80, 10), Mode::Normal, None, false);
        let strip = out.lines().next().unwrap();
        // Drawn two columns past the branch the strip hangs on, so every span
        // above lands at its own column plus two.
        let at = |col: usize| strip.chars().nth(col + 2);
        assert_eq!(at(0), Some(' '), "{strip:?}");
        assert_eq!(at(1), Some('\u{65e5}'), "{strip:?}");
        assert_eq!(at(5), Some('\u{8a9e}'), "the name is drawn narrower than it is: {strip:?}");
        // The join sits in its own five columns after the tab (a space, four
        // of line), and the next tab starts where its span says.
        assert_eq!(at(7), Some(' '), "the join landed inside a tab: {strip:?}");
        assert_eq!(at(8), Some('\u{2500}'), "the join landed inside a tab: {strip:?}");
        assert_eq!(at(11), Some('\u{2500}'), "{strip:?}");
        assert_eq!(at(12), Some(' '), "the next tab is not at its span: {strip:?}");
        assert_eq!(at(13), Some('b'), "the next tab is not at its span: {strip:?}");
    }

    #[test]
    fn a_stack_inside_a_tab_opens_under_the_strip() {
        // The other nesting: a stack that is a tab hangs its rows under its
        // own name in the strip.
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
        // the strip starts at 2, ` left` takes 2..7 and the join 7..12, so
        // the tab starts at 12 and its rows' text two columns inside that,
        // with the name after its space, not stranded under the first tab.
        let second = out.lines().nth(1).unwrap();
        let name = second[..second.find("right").unwrap()].chars().count();
        assert_eq!(name, 15, "the rows sit under the wrong tab: {second:?}");
        assert!(second.contains("right") && out.lines().nth(2).unwrap().contains("deep"), "{out}");

        // Closed, the rows stay where they were, as a closed group's do in a
        // stack, so the pane under them keeps its size.
        h.tree.focus(a);
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        let closed = out.lines().nth(1).unwrap();
        assert_eq!(closed[..closed.find("right").unwrap()].chars().count(), 15, "{out}");
    }

    #[test]
    fn every_stack_in_a_strip_hangs_its_rows_side_by_side() {
        // `fish`, then two stacks of two as tabs: both lists hang under their
        // own names, side by side, open or not, and the loop meets the strip
        // rather than running a line out of one list through the other.
        let (mut tree, fish) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("fish"));
        let a = tree.split(fish, Layout::SplitH, Leaf::new("@2", "%2").with_title("a1")).unwrap();
        let b = tree.split(a, Layout::SplitH, Leaf::new("@4", "%4").with_title("b1")).unwrap();
        let a2 = tree.split(a, Layout::SplitV, Leaf::new("@3", "%3").with_title("a2")).unwrap();
        tree.retype(a, Layout::Stacked);
        let b2 = tree.split(b, Layout::SplitV, Leaf::new("@5", "%5").with_title("b2")).unwrap();
        tree.retype(b, Layout::Stacked);
        tree.retype(fish, Layout::Tabbed);
        let first = tree.parent(a).unwrap();
        let second = tree.parent(b).unwrap();
        assert_eq!(tree.container(tree.root).unwrap().children, vec![fish, first, second]);
        let panes = ["%1", "%2", "%3", "%4", "%5"];
        let mut h = Harness { tree, terms: terms_for(&panes), selection: None };
        for open in [a2, b2, fish] {
            h.tree.focus(open);
            let out = picture(&h, 58, 8);
            let rows: Vec<&str> = out.lines().collect();
            assert_eq!(
                rows[..3],
                [
                    "┌─ fish ──── stacked (2) ──── stacked (2) ───────────────┐",
                    "│           ├─ a1            ├─ b1                       │",
                    "│           └─ a2            └─ b2                       │",
                ],
                "{out}"
            );
        }
    }

    #[test]
    fn a_strip_nested_under_a_tab_shows_every_name() {
        // The nested strip starts under the tab that names it but runs on past
        // it: held to that tab's own columns, a short name like `tabbed (2)`
        // left room for one tab, so the other was scrolled off whichever was
        // open.
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("waymux"));
        let b = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("ttree")).unwrap();
        tree.split(b, Layout::SplitH, Leaf::new("@3", "%3").with_title("python")).unwrap();
        tree.retype(a, Layout::Tabbed);
        let fish = tree.split(a, Layout::SplitH, Leaf::new("@4", "%4").with_title("fish")).unwrap();
        tree.retype(a, Layout::Tabbed);
        let nested = tree.parent(a).unwrap();
        assert_ne!(nested, tree.root, "the pair must be a group of its own");
        let mut h = Harness { tree, terms: terms_for(&["%1", "%2", "%3", "%4"]), selection: None };
        for open in [fish, a] {
            h.tree.focus(open);
            let out = picture(&h, 58, 5);
            let rows: Vec<&str> = out.lines().collect();
            assert!(rows[0].contains(" tabbed (2)"), "{out}");
            assert!(rows[0].contains("ttree") && rows[0].contains("python"), "{out}");
            assert!(rows[1].contains("waymux") && rows[1].contains("fish"), "{out}");
        }
    }

    #[test]
    fn the_indent_counts_groups_not_splits() {
        let (mut h, a, b) = harness();
        let c = h.tree.split(b, Layout::SplitV, Leaf::new("@3", "%3")).unwrap();
        h.tree.retype(c, Layout::Stacked);
        let stack = h.tree.parent(c).unwrap();
        let area = Rect::new(0, 0, 80, 24);
        // A stack inside a plain split owns a column for its stroke and draws
        // its own rows two columns in from it, across the rest of the width.
        let lines = h.tree.header_lines(stack, area);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines.iter().all(|l| l.stroke == 0), "{lines:?}");
        // The last column is the loop's right side, so no row is given it.
        assert!(lines.iter().all(|l| l.rect.x == 2 && l.rect.width == 77), "{lines:?}");
        assert!(
            h.tree.header_lines(h.tree.root, area).is_empty(),
            "a split has no header of its own"
        );

        // Inside a strip, the same rows are the group's, starting under the
        // tab that names them: the second of two, indented.
        h.tree.retype(a, Layout::Tabbed);
        h.tree.focus(c);
        let lines = h.tree.header_lines(h.tree.root, area);
        assert!(matches!(lines[0].band, Band::Tabs { .. }), "{lines:?}");
        assert_eq!(lines[0].rect, Rect::new(2, 0, 77, 1));
        // In the strip's own columns ` left` is 0..5 and the join 5..10, so
        // the stack's tab starts at 10, which is column 12 on screen; its rows
        // hang off that column two columns in and run on to the strip's end,
        // so a short tab name never cuts off the names under it.
        let nested: Vec<_> = lines[1..].iter().collect();
        assert_eq!(nested.len(), 2, "{lines:?}");
        assert!(nested.iter().all(|l| l.stroke == 12), "{nested:?}");
        assert!(nested.iter().all(|l| l.rect.x == 14 && l.rect.width == 65), "{nested:?}");
        assert!(h.tree.header_hoisted(stack), "the stack's rows are the strip's now");
    }

    /// The picture a mockup is of: the body without the command bar, and with
    /// the blank columns past the end of each row dropped, so what a test
    /// asserts can be read beside the drawing it came from.
    fn picture(h: &Harness, width: u16, height: u16) -> String {
        let out = draw(h, Rect::new(0, 0, width, height + 1), Mode::Normal, None, false);
        out.lines()
            .take(usize::from(height))
            .map(|line| line.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn terms_for(panes: &[&str]) -> std::sync::Arc<Terms> {
        let terms = Terms::new();
        for pane in panes {
            terms.ensure(pane, 22, 38);
        }
        terms
    }

    /// A stack of two panes, the first one showing.
    fn stack_of_two() -> Harness {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("ttree"));
        tree.split(a, Layout::SplitV, Leaf::new("@2", "%2").with_title("fish")).unwrap();
        tree.retype(a, Layout::Stacked);
        tree.focus(a);
        Harness { tree, terms: terms_for(&["%1", "%2"]), selection: None }
    }

    /// The same stack, but the pane on screen is a pair side by side.
    fn split_in_a_group() -> Harness {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("nvim"));
        tree.split(a, Layout::SplitV, Leaf::new("@2", "%2").with_title("fish")).unwrap();
        tree.retype(a, Layout::Stacked);
        tree.split(a, Layout::SplitH, Leaf::new("@3", "%3").with_title("claude")).unwrap();
        let body = tree.parent(a).unwrap();
        tree.set_name(body, "ttree");
        tree.focus(a);
        Harness { tree, terms: terms_for(&["%1", "%2", "%3"]), selection: None }
    }

    /// A stack whose open row is a tabbed group, whose open tab is a pair.
    fn strip_over_a_split() -> Harness {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("claude"));
        tree.split(a, Layout::SplitV, Leaf::new("@4", "%4").with_title("fish")).unwrap();
        tree.retype(a, Layout::Stacked);
        let b = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("htop")).unwrap();
        tree.split(b, Layout::SplitH, Leaf::new("@3", "%3").with_title("wide")).unwrap();
        tree.retype(a, Layout::Tabbed);
        let tabs = tree.parent(a).unwrap();
        tree.set_name(tabs, "agents");
        tree.focus(a);
        tree.split(a, Layout::SplitH, Leaf::new("@5", "%5").with_title("cargo")).unwrap();
        let pair = tree.parent(a).unwrap();
        tree.set_name(pair, "claude");
        tree.focus(a);
        Harness { tree, terms: terms_for(&["%1", "%2", "%3", "%4", "%5"]), selection: None }
    }

    /// A stack whose open row is a pair, whose right half is itself a stack.
    fn group_in_a_split() -> Harness {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("nvim"));
        tree.split(a, Layout::SplitV, Leaf::new("@2", "%2").with_title("fish")).unwrap();
        tree.retype(a, Layout::Stacked);
        let c = tree.split(a, Layout::SplitH, Leaf::new("@3", "%3").with_title("claude")).unwrap();
        tree.split(c, Layout::SplitV, Leaf::new("@4", "%4").with_title("cargo")).unwrap();
        tree.retype(c, Layout::Stacked);
        let nested = tree.parent(c).unwrap();
        let body = tree.parent(nested).unwrap();
        tree.set_name(body, "ttree");
        tree.focus(c);
        Harness { tree, terms: terms_for(&["%1", "%2", "%3", "%4"]), selection: None }
    }

    /// A stack of three whose last row is a stack of two.
    fn nested_list() -> Harness {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("ttree"));
        let b = tree.split(a, Layout::SplitV, Leaf::new("@2", "%2").with_title("fish")).unwrap();
        let c = tree.split(b, Layout::SplitV, Leaf::new("@3", "%3").with_title("claude")).unwrap();
        let d = tree.split(c, Layout::SplitH, Leaf::new("@4", "%4").with_title("htop")).unwrap();
        tree.retype(c, Layout::Stacked);
        let nested = tree.parent(c).unwrap();
        tree.set_name(nested, "agents");
        tree.retype(a, Layout::Stacked);
        tree.focus(d);
        Harness { tree, terms: terms_for(&["%1", "%2", "%3", "%4"]), selection: None }
    }

    /// A plain pane with a group beside it.
    fn group_beside_pane() -> Harness {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("user@dev"));
        let g = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("ttree")).unwrap();
        tree.split(g, Layout::SplitV, Leaf::new("@3", "%3").with_title("fish")).unwrap();
        tree.retype(g, Layout::Stacked);
        tree.focus(g);
        Harness { tree, terms: terms_for(&["%1", "%2", "%3"]), selection: None }
    }

    #[test]
    fn a_group_is_one_square_box_whose_open_row_is_the_panes_top() {
        // The box opens at the first row, carries down past the rest of the
        // list, along the bottom and up the right, which climbs to the open
        // row and turns into it. The pane has no title rule of
        // its own: the row the line turns into already names it.
        let h = stack_of_two();
        assert_eq!(
            picture(&h, 58, 6),
            [
                "┌─ ttree ────────────────────────────────────────────────┐",
                "├─ fish                                                  │",
                "│                                                        │",
                "│                                                        │",
                "│                                                        │",
                "└────────────────────────────────────────────────────────┘",
            ]
            .join("\n"),
        );
        // And the same shape holds at a phone's width.
        assert_eq!(
            picture(&h, 34, 5),
            [
                "┌─ ttree ────────────────────────┐",
                "├─ fish                          │",
                "│                                │",
                "│                                │",
                "└────────────────────────────────┘",
            ]
            .join("\n"),
        );
    }

    #[test]
    fn the_loop_climbs_to_whichever_row_is_open() {
        // Rows above the open one are outside the loop and rows below it are
        // inside, so moving along the stack moves the loop with it.
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("ttree"));
        let b = tree.split(a, Layout::SplitV, Leaf::new("@2", "%2").with_title("fish")).unwrap();
        let c = tree.split(b, Layout::SplitV, Leaf::new("@3", "%3").with_title("claude")).unwrap();
        tree.retype(a, Layout::Stacked);
        tree.focus(b);
        let mut h = Harness { tree, terms: terms_for(&["%1", "%2", "%3"]), selection: None };
        assert_eq!(
            picture(&h, 58, 6),
            [
                "┌─ ttree",
                "├─ fish ─────────────────────────────────────────────────┐",
                "├─ claude                                                │",
                "│                                                        │",
                "│                                                        │",
                "└────────────────────────────────────────────────────────┘",
            ]
            .join("\n"),
        );
        // The header is the same height whichever row is open, so the pane
        // under it keeps its size.
        let before = h.tree.layout(Rect::new(0, 0, 58, 6))[b];
        h.tree.focus(c);
        let out = picture(&h, 58, 6);
        let rows: Vec<&str> = out.lines().collect();
        assert_eq!(rows[0], "┌─ ttree", "{out}");
        assert_eq!(rows[1], "├─ fish", "{out}");
        assert!(rows[2].starts_with("├─ claude ──") && rows[2].ends_with('┐'), "{out}");
        assert_eq!(h.tree.layout(Rect::new(0, 0, 58, 6))[c], before);
    }

    #[test]
    fn tabs_are_the_top_of_their_box() {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("nvim"));
        let b = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("claude")).unwrap();
        tree.split(b, Layout::SplitH, Leaf::new("@3", "%3").with_title("cargo")).unwrap();
        tree.retype(a, Layout::Tabbed);
        tree.focus(a);
        let mut h = Harness { tree, terms: terms_for(&["%1", "%2", "%3"]), selection: None };
        // A space and four columns of line between two tabs, and the line
        // running on after the last one: a tab has no arrow on either side.
        assert_eq!(
            picture(&h, 58, 5),
            [
                "┌─ nvim ──── claude ──── cargo ──────────────────────────┐",
                "│                                                        │",
                "│                                                        │",
                "│                                                        │",
                "└────────────────────────────────────────────────────────┘",
            ]
            .join("\n"),
        );
        h.tree.focus(h.tree.container(h.tree.root).unwrap().children[2]);
        let out = picture(&h, 58, 5);
        assert!(out.starts_with("┌─ nvim ──── claude ──── cargo ──"), "{out}");
    }

    #[test]
    fn a_group_nested_in_a_list_hangs_off_a_branch_of_its_own() {
        // The outer line carries on down past every row of its own list, so
        // even its last row is a branch; a nested level ends with its last row
        // and says so with `└`. The loop goes to the innermost open row, which
        // names the pane on screen.
        let h = nested_list();
        assert_eq!(
            picture(&h, 58, 9),
            [
                "┌─ ttree",
                "├─ fish",
                "├─ agents (2)",
                "│ ├─ claude",
                "│ └─ htop ───────────────────────────────────────────────┐",
                "│                                                        │",
                "│                                                        │",
                "│                                                        │",
                "└────────────────────────────────────────────────────────┘",
            ]
            .join("\n"),
        );
    }

    #[test]
    fn a_split_inside_a_group_is_boxes_under_the_header() {
        // The open row names the group, not the panes, so each pane of a split
        // is a box with its own title. The ones directly under the header take
        // the box's sides into their top edges at `├` and `┤`; where two panes
        // meet, both edges are drawn and the line breaks between them.
        let h = split_in_a_group();
        assert_eq!(
            picture(&h, 58, 6),
            [
                "┌─ ttree (2) ────────────────────────────────────────────┐",
                "├─ fish                                                  │",
                "├─── nvim ──────────────────┐┌─── claude ────────────────┤",
                "│                           ││                           │",
                "│                           ││                           │",
                "└───────────────────────────┘└───────────────────────────┘",
            ]
            .join("\n"),
        );
    }

    #[test]
    fn a_strip_in_a_list_opens_onto_a_split() {
        // Stack, then tabs, then a split, all in one box. The open tabbed
        // group's row is its strip, here the stack's first, and the loop
        // points at it from after its last tab.
        let h = strip_over_a_split();
        assert_eq!(
            picture(&h, 58, 8),
            [
                "┌─ claude (2) ──── htop ──── wide ───────────────────────┐",
                "├─ fish                                                  │",
                "├─── claude ────────────────┐┌─── cargo ─────────────────┤",
                "│                           ││                           │",
                "│                           ││                           │",
                "│                           ││                           │",
                "│                           ││                           │",
                "└───────────────────────────┘└───────────────────────────┘",
            ]
            .join("\n"),
        );
    }

    #[test]
    fn a_group_in_a_split_is_a_box_of_its_own() {
        // A group nested beside a pane draws its own box, like the pane, and
        // its loop comes up to its own open row and meets the outer box's
        // right side there.
        let h = group_in_a_split();
        assert_eq!(
            picture(&h, 58, 8),
            [
                "┌─ ttree (2) ────────────────────────────────────────────┐",
                "├─ fish                                                  │",
                "├─── nvim ──────────────────┐┌─ claude ──────────────────┤",
                "│                           │├─ cargo                    │",
                "│                           ││                           │",
                "│                           ││                           │",
                "│                           ││                           │",
                "└───────────────────────────┘└───────────────────────────┘",
            ]
            .join("\n"),
        );
    }

    #[test]
    fn a_group_right_under_a_header_takes_its_line_into_its_corner() {
        // Its first row sits where the header's line comes down, so the
        // corner is `├`, as a pane's would be; its loop closes on its own.
        let h = {
            let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("claude"));
            tree.split(a, Layout::SplitV, Leaf::new("@2", "%2").with_title("fish")).unwrap();
            tree.retype(a, Layout::Stacked);
            tree.split(a, Layout::SplitH, Leaf::new("@3", "%3").with_title("nvim")).unwrap();
            let c =
                tree.split(a, Layout::SplitV, Leaf::new("@4", "%4").with_title("cargo")).unwrap();
            tree.retype(a, Layout::Stacked);
            tree.focus(c);
            Harness { tree, terms: terms_for(&["%1", "%2", "%3", "%4"]), selection: None }
        };
        assert_eq!(
            picture(&h, 58, 8),
            [
                "┌─ splith (2) ───────────────────────────────────────────┐",
                "├─ fish                                                  │",
                "├─ claude                    ┌─── nvim ──────────────────┤",
                "├─ cargo ───────────────────┐│                           │",
                "│                           ││                           │",
                "│                           ││                           │",
                "│                           ││                           │",
                "└───────────────────────────┘└───────────────────────────┘",
            ]
            .join("\n"),
        );
    }

    #[test]
    fn panes_one_above_the_other_in_a_group_each_close_their_box() {
        // `claude` closes with its own bottom and `logs` opens with its own
        // top, so the line breaks between them.
        let h = {
            let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("nvim"));
            tree.split(a, Layout::SplitV, Leaf::new("@2", "%2").with_title("fish")).unwrap();
            tree.retype(a, Layout::Stacked);
            let b =
                tree.split(a, Layout::SplitH, Leaf::new("@3", "%3").with_title("claude")).unwrap();
            tree.split(b, Layout::SplitV, Leaf::new("@5", "%5").with_title("logs")).unwrap();
            tree.focus(a);
            Harness { tree, terms: terms_for(&["%1", "%2", "%3", "%5"]), selection: None }
        };
        assert_eq!(
            picture(&h, 58, 9),
            [
                "┌─ splith (2) ───────────────────────────────────────────┐",
                "├─ fish                                                  │",
                "├─── nvim ──────────────────┐┌─── claude ────────────────┤",
                "│                           ││                           │",
                "│                           ││                           │",
                "│                           │└───────────────────────────┘",
                "│                           │┌─── logs ──────────────────┐",
                "│                           ││                           │",
                "└───────────────────────────┘└───────────────────────────┘",
            ]
            .join("\n"),
        );
    }

    #[test]
    fn a_pane_with_no_group_over_it_keeps_its_own_box() {
        // Nothing wraps it, so there is no box to hand its left and its
        // bottom to, and two neighbours still meet as two frames.
        let (h, _a, _b) = harness();
        let out = picture(&h, 58, 4);
        let rows: Vec<&str> = out.lines().collect();
        assert!(rows[0].starts_with("┌ left "), "{out}");
        assert!(rows[0].contains("┐┌ right "), "{out}");
        assert!(rows[0].ends_with('┐'), "{out}");
        assert!(rows[3].starts_with('└') && rows[3].ends_with('┘'), "{out}");
        assert!(!out.contains('◂'), "a loop where no group is:\n{out}");
    }

    #[test]
    fn a_group_beside_a_plain_pane_spends_no_column_on_its_box() {
        // The group's box is the frame of the pane inside it, so the plain
        // pane's right side and the box's left meet as two lines, exactly as
        // two plain panes do.
        let h = group_beside_pane();
        assert_eq!(
            picture(&h, 58, 6),
            [
                "┌ user@dev ─────────────────┐┌─ ttree ───────────────────┐",
                "│                           │├─ fish                     │",
                "│                           ││                           │",
                "│                           ││                           │",
                "│                           ││                           │",
                "└───────────────────────────┘└───────────────────────────┘",
            ]
            .join("\n"),
        );
    }

    #[test]
    fn the_whole_box_takes_the_active_colour_when_focus_is_inside_it() {
        // One line is the group's frame, header rows included.
        let h = stack_of_two();
        let area = Rect::new(0, 0, 58, 7);
        let hidden = sidebar::Prefs { visible: false, ..sidebar::Prefs::default() };
        let theme = theme();
        let t = render_to(&h, area, Mode::Normal, None, false, hidden, &[], None, None);
        let cell = |x: u16, y: u16| t.backend().buffer()[(x, y)].clone();
        for (x, y, glyph) in [
            (0, 0, "┌"),
            (1, 0, "─"),
            (9, 0, "─"),
            (10, 0, "─"),
            (57, 0, "┐"),
            (0, 1, "├"),
            (0, 4, "│"),
            (0, 5, "└"),
            (57, 5, "┘"),
            (57, 2, "│"),
        ] {
            let c = cell(x, y);
            assert_eq!(c.symbol(), glyph, "at {x},{y}");
            assert_eq!(c.fg, theme.active, "at {x},{y} the box is not lit");
        }
        // No marker in front of the open row: its name is coloured, and never
        // bold, since nothing in a header is.
        assert_eq!(cell(2, 0).symbol(), " ");
        assert_eq!(cell(3, 0).symbol(), "t");
        assert_eq!(cell(3, 0).fg, theme.active);
        assert!(!cell(3, 0).modifier.contains(Modifier::BOLD), "the open row is bold");
        let curves = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .filter(|(x, y)| {
                matches!(t.backend().buffer()[(*x, *y)].symbol(), "╭" | "╮" | "╰" | "╯" | "▌")
            })
            .count();
        assert_eq!(curves, 0, "a rounded corner or the accent bar came back");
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
        let (plain, _a, _b) = harness();
        // And a group, whose stroke has corners to place at every edge of a
        // rect that may have no room for any of them.
        for h in [plain, stack_of_two(), group_in_a_split(), strip_over_a_split()] {
            for (w, rows) in [(1u16, 1u16), (3, 2), (6, 3), (20, 4), (2, 20)] {
                let out = draw(&h, Rect::new(0, 0, w, rows), Mode::Normal, None, true);
                assert!(!out.is_empty());
            }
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
