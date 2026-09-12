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
use crate::terms::Terms;
use crate::tree::{content_rect, Layout, NodeId, Tree, MIN_LEAF};

/// A modal text prompt (importing a window by id or name).
pub struct Prompt {
    pub title: String,
    pub input: String,
    pub hint: String,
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
}

/// The area the tree is laid out in: everything except the command bar.
pub fn body_area(full: Rect) -> Rect {
    RLayout::vertical([Constraint::Fill(1), Constraint::Length(1)]).split(full)[0]
}

pub fn render(frame: &mut Frame, ctx: &RenderCtx, fx: &mut Animations) {
    let full = frame.area();
    let chunks = RLayout::vertical([Constraint::Fill(1), Constraint::Length(1)]).split(full);
    let body = chunks[0];

    // An empty workspace says so rather than showing a blank screen that looks
    // like a hang.
    if ctx.tree.is_empty() {
        let note = Paragraph::new("No panes. Alt+Enter opens one, Alt+i imports a tmux window.")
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

    draw_status_bar(frame, chunks[1], ctx);

    if let Some(prompt) = ctx.prompt {
        draw_prompt(frame, full, prompt, ctx.theme);
    }
    if ctx.show_help {
        draw_help(frame, full, ctx.theme);
    }

    // Effects paint over the finished frame, so an animation can dissolve or
    // slide whatever was just drawn without any widget knowing about it.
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
        Layout::Tabbed => {
            draw_tab_strip(frame, ctx, id, rect);
            if let Some(visible) = ctx.tree.visible_child(id) {
                draw_node(frame, ctx, fx, visible);
            }
        }
        Layout::Stacked => {
            draw_stack_titles(frame, ctx, id, rect);
            if let Some(visible) = ctx.tree.visible_child(id) {
                draw_node(frame, ctx, fx, visible);
            }
        }
    }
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
    let focused = ctx.tree.focused_leaf() == Some(id);
    let dragging = matches!(ctx.drag, Some(Drag::Pane { id: dragged, .. }) if dragged == id);

    let border_style = if focused {
        Style::default().fg(ctx.theme.active).add_modifier(Modifier::BOLD)
    } else if dragging {
        Style::default().fg(ctx.theme.icon)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    // The title carries the facts that change how the pane behaves: a dead
    // process, extra tmux panes inside the window, flow control kicking in.
    let mut title = String::new();
    title.push(' ');
    if leaf.title.is_empty() {
        title.push_str(if leaf.window.is_empty() { "pane" } else { &leaf.window });
    } else {
        title.push_str(&leaf.title);
    }
    if leaf.panes > 1 {
        title.push_str(&format!(" [{} tmux panes]", leaf.panes));
    }
    if leaf.is_dead() {
        title.push_str(" [dead]");
    }
    if ctx
        .terms
        .get(&leaf.pane)
        .map(|t| t.lock().map(|t| t.paused).unwrap_or(false))
        .unwrap_or(false)
    {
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

    if let Some(reason) = &leaf.dead {
        let text = vec![
            Line::from(Span::styled(
                format!("This pane's window is gone ({reason}).",),
                Style::default().fg(Color::Gray),
            )),
            Line::from(Span::styled(
                "Alt+Enter respawns it, Alt+q closes it.",
                Style::default().fg(Color::DarkGray),
            )),
        ];
        frame.render_widget(Clear, content);
        frame.render_widget(Paragraph::new(text).centered(), centered_rows(content, 2));
        return;
    }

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
    let screen = guard.parser.screen();

    // A screen whose size does not match the rect is a pane tmux has not been
    // told about yet (mid-drag, or one frame behind a resize). Clearing first
    // means the stale frame shows as itself instead of bleeding into whatever
    // was underneath.
    if screen.size() != (content.height, content.width) {
        frame.render_widget(Clear, content);
    }
    frame.render_widget(tui_term::widget::PseudoTerminal::new(screen), content);

    if focused && !screen.hide_cursor() {
        let (row, col) = screen.cursor_position();
        if row < content.height && col < content.width {
            frame.set_cursor_position((content.x + col, content.y + row));
        }
    }
}

fn draw_tab_strip(frame: &mut Frame, ctx: &RenderCtx, id: NodeId, rect: Rect) {
    let Some(container) = ctx.tree.container(id) else { return };
    let header_h = hit::header_height(ctx.tree, id, rect);
    if header_h == 0 {
        return;
    }
    let header = Rect::new(rect.x, rect.y, rect.width, header_h);
    frame.render_widget(Paragraph::new("").style(Style::default().bg(ctx.theme.bar_bg)), header);
    let visible = ctx.tree.visible_child(id);
    let focused_group = on_focus_path(ctx.tree, id);
    for (index, span) in hit::tab_spans(container.children.len(), header).iter().enumerate() {
        let child = container.children[index];
        let selected = Some(child) == visible;
        let style = if selected && focused_group {
            Style::default()
                .bg(ctx.theme.pill_bg)
                .fg(ctx.theme.pill_fg)
                .add_modifier(Modifier::BOLD)
        } else if selected {
            Style::default().bg(ctx.theme.selection_bg).fg(ctx.theme.bar_fg)
        } else {
            Style::default().bg(ctx.theme.bar_bg).fg(ctx.theme.bar_fg)
        };
        let label = format!(" {} ", node_label(ctx.tree, child));
        frame.render_widget(
            Paragraph::new(truncate(&label, span.width as usize)).style(style),
            *span,
        );
    }
}

fn draw_stack_titles(frame: &mut Frame, ctx: &RenderCtx, id: NodeId, rect: Rect) {
    let Some(container) = ctx.tree.container(id) else { return };
    let visible = ctx.tree.visible_child(id);
    let focused_group = on_focus_path(ctx.tree, id);
    for (index, row) in hit::stack_rows(container.children.len(), rect).iter().enumerate() {
        let child = container.children[index];
        let selected = Some(child) == visible;
        let style = if selected && focused_group {
            Style::default()
                .bg(ctx.theme.pill_bg)
                .fg(ctx.theme.pill_fg)
                .add_modifier(Modifier::BOLD)
        } else if selected {
            Style::default().bg(ctx.theme.selection_bg).fg(ctx.theme.bar_fg)
        } else {
            Style::default().bg(ctx.theme.bar_bg).fg(ctx.theme.bar_fg)
        };
        let marker = if selected { "▾" } else { "▸" };
        let label = format!(" {marker} {} ", node_label(ctx.tree, child));
        frame
            .render_widget(Paragraph::new(truncate(&label, row.width as usize)).style(style), *row);
    }
}

/// A short name for a node: a leaf's title, or what a container holds.
fn node_label(tree: &Tree, id: NodeId) -> String {
    if let Some(leaf) = tree.leaf(id) {
        if !leaf.title.is_empty() {
            return leaf.title.clone();
        }
        if !leaf.window.is_empty() {
            return leaf.window.clone();
        }
        return "pane".to_string();
    }
    match tree.container(id) {
        Some(c) => format!("{} ({})", c.layout.label(), c.children.len()),
        None => String::new(),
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
    let label = format!(" {} {} ", node_label(ctx.tree, dragged), zone.label());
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

fn draw_status_bar(frame: &mut Frame, bar: Rect, ctx: &RenderCtx) {
    let theme = ctx.theme;
    let bar_style = Style::default().bg(theme.bar_bg).fg(theme.bar_fg);
    frame.render_widget(Paragraph::new("").style(bar_style), bar);

    let (label, hints) = match ctx.mode {
        Mode::Normal => (
            " TILE ",
            "Alt+hjkl focus  Alt+Shift+hjkl move  Alt+Enter new  Alt+w/s tab/stack  Alt+r resize  Alt+? help",
        ),
        Mode::Resize => (" RESIZE ", "hjkl grow  Shift+hjkl shrink  Esc done"),
        Mode::Prefix => (" PREFIX ", "waiting for a tiling key (again to send it through)"),
    };
    let pill = Rect::new(bar.x, bar.y, (label.len() as u16).min(bar.width), 1);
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
    let width = 74u16.min(area.width);
    let height = (keymap::HELP.len() as u16 + 4).min(area.height);
    let rect = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let lines: Vec<Line> = keymap::HELP
        .iter()
        .map(|(keys, what)| {
            if keys.is_empty() {
                Line::from("")
            } else {
                Line::from(vec![
                    Span::styled(
                        format!(" {keys:<22}"),
                        Style::default().fg(theme.active).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw((*what).to_string()),
                ])
            }
        })
        .collect();
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" ttree-tile ")
                .border_style(Style::default().fg(theme.active)),
        ),
        rect,
    );
}

/// Center `rows` rows vertically inside `area`.
fn centered_rows(area: Rect, rows: u16) -> Rect {
    let rows = rows.min(area.height);
    Rect::new(area.x, area.y + area.height.saturating_sub(rows) / 2, area.width, rows)
}

/// Cut a label to fit, on a character boundary, with an ellipsis when it had to
/// lose something.
fn truncate(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if s.chars().count() <= width {
        return s.to_string();
    }
    if width == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(width - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Leaf;
    use ratatui::{backend::TestBackend, Terminal};

    fn theme() -> Theme {
        Theme::default()
    }

    struct Harness {
        tree: Tree,
        terms: std::sync::Arc<Terms>,
    }

    fn harness() -> (Harness, NodeId, NodeId) {
        let (mut tree, a) = Tree::with_leaf(Leaf::new("@1", "%1").with_title("left"));
        let b = tree.split(a, Layout::SplitH, Leaf::new("@2", "%2").with_title("right")).unwrap();
        let terms = Terms::new();
        terms.ensure("%1", 22, 38);
        terms.ensure("%2", 22, 38);
        (Harness { tree, terms }, a, b)
    }

    fn draw(h: &Harness, area: Rect, mode: Mode, drag: Option<Drag>, help: bool) -> String {
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let rects = h.tree.layout(body_area(area));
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
                };
                render(frame, &ctx, &mut fx);
            })
            .unwrap();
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

    #[test]
    fn both_panes_are_drawn_with_their_titles() {
        let (h, _a, _b) = harness();
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        assert!(out.contains("left"), "{out}");
        assert!(out.contains("right"), "{out}");
        // The command bar is on the last row.
        let last = out.lines().last().unwrap();
        assert!(last.contains("TILE"), "{last}");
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
    fn a_dead_pane_explains_itself_instead_of_going_blank() {
        let (mut h, a, _b) = harness();
        h.tree.leaf_mut(a).unwrap().dead = Some("the window closed".into());
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, false);
        assert!(out.contains("gone"), "{out}");
        assert!(out.contains("respawns"), "{out}");
        assert!(out.contains("dead"), "the title should say so too: {out}");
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
        for (mode, want) in
            [(Mode::Normal, "TILE"), (Mode::Resize, "RESIZE"), (Mode::Prefix, "PREFIX")]
        {
            let out = draw(&h, Rect::new(0, 0, 80, 24), mode, None, false);
            let last = out.lines().last().unwrap();
            assert!(last.contains(want), "{mode:?} bar was {last}");
        }
    }

    #[test]
    fn help_lists_the_bindings() {
        let (h, _a, _b) = harness();
        let out = draw(&h, Rect::new(0, 0, 80, 24), Mode::Normal, None, true);
        assert!(out.contains("focus left"), "{out}");
        assert!(out.contains("re-parent"), "{out}");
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
