# Design: i3-style tiling manager for ttree

Date: 2026-09-12
Status: **implemented** (M0-M7; see "Implementation notes" at the end for what
shipped, what the spikes found, and the two places the code deliberately
departs from the sketch below)
Related: [`docs/explorations/2026-09-10-i3-tiling-direction.md`](../../explorations/2026-09-10-i3-tiling-direction.md) - the spike that produced the architecture decision below.

## Decisions carried in from the spike

- **Mechanism:** tmux control mode (`tmux -C`). One control client streams `%output` for
  every pane in every window of the attached session at once, which is what makes
  compositing many tmux windows into one screen possible.
- **Structure:** a Cargo workspace. A shared `ttree-core` lib crate, the existing `ttree`
  binary (tree browser + preview, unchanged), and a new tiling binary (placeholder name
  `ttree-tile`).
- **Scope:** plan the full vision, delivered in phased milestones.
- **Relationship to the existing app:** the tree browser and live preview are untouched.
  Tiling is a new, separate mode / binary sharing the same tmux plumbing, not a
  replacement.

## Goals

- **Performance is an explicit hard requirement, not a nice-to-have.** Cheap re-layout on
  every frame/resize, cheap focus/move mutations, no needless allocation in the render hot
  path, and no wasted work on an idle tick. See "Core data model" below for the concrete
  rules this implies, drawn from researching i3's and sway's actual internals.
- Arbitrarily nested containers of live tmux panes: `SplitH`, `SplitV`, `Tabbed`,
  `Stacked`, nesting without limit, matching i3's container model.
- Mouse support: click to focus, drag a border to resize, drag a pane to re-parent it
  elsewhere in the tree.
- Animated transitions (open, close, tab switch, drag preview, resize) rendered through
  ratatui, using frozen-frame chrome animation rather than live PTY resizing per frame.
- tmux stays the server: sessions persist and survive ttree-tile restarting; other tmux
  clients can still attach to any individual window.

## Non-goals (v1)

- Replacing ttree's tree browser or preview.
- ttree becoming its own multiplexer/daemon (architecture C from the spike) - only a
  fallback if control mode proves inadequate.
- A web client, a plugin system, multiplayer, Windows support.
- Multiple named workspaces (i3 has these; plausible stretch goal, not v1).

## Workspace restructure (milestone M0)

Convert the repo to a Cargo workspace:

- **`ttree-core`** (lib crate): `tmux_client.rs` (extended with a control-mode client),
  `theme.rs`, config-dir helpers, and the input layer currently embedded in `ttree`'s
  `main.rs` - SGR mouse decoding, the forwarding gate, the OSC 52 scanner, key encoding
  (see CLAUDE.md's note on where these are tested today). This is a pure extraction: same
  logic, same tests, moved so both binaries can use it.
- **`ttree`** (binary): today's tree browser + embedded-PTY preview. No behavior change.
- **`ttree-tile`** (binary, name a placeholder): the new tiling manager described below.

M0 ships alone, verified by `cargo clippy --all-targets --locked -- -D warnings` and
`cargo test` staying green with unchanged `ttree` behavior, before any tiling feature
code is written.

## Core data model

Informed by researching i3's and sway's actual internals for the performance
requirement below - full findings in
[`docs/explorations/2026-09-12-i3-sway-data-structures-research.md`](../../explorations/2026-09-12-i3-sway-data-structures-research.md).
Three decisions carry over directly: an arena with typed indices instead of pointers or
nested `Box`, a display-order list separate from a focus-order list (i3's `nodes_head` /
`focus_head` split), and weights as the persisted truth with rects recomputed top-down
every frame rather than stored as state (i3's `percent` vs. its explicitly-ephemeral
`rect`).

```rust
new_key_type! { struct NodeId; } // slotmap, or an equivalent Vec<Option<Node>> + free list

enum Layout { SplitH, SplitV, Tabbed, Stacked }

struct Container {
    layout: Layout,
    parent: Option<NodeId>,
    children: Vec<NodeId>,     // display order - a Vec, not a linked list: every layout
                                // pass iterates all of them anyway (sway's tradeoff)
    weights: Vec<f32>,         // parallel to children, renormalized to sum to 1.0 on
                                // attach/detach (i3's con_fix_percent)
    focus_order: Vec<NodeId>,  // same members as children, most-recently-focused first
                                // (i3's focus_head), updated by remove + push-front and
                                // bubbled to the parent on every focus change
    rect: Rect,                // last-committed rect, cached only so a resize can skip
                                // recursing into a subtree whose rect didn't change
}

struct Leaf {
    parent: Option<NodeId>,
    tmux_window_id: String,    // "@123"
    parser: VtParser,          // vt100, or a replacement evaluated in the risk list below
    rect: Rect,                // last rect actually pushed to tmux via resize-window
    generation: u64,           // bumped when the parser processes new bytes; compared
                                // against "last drawn" to skip re-blitting unchanged content
    title: String,
}

enum Node { Container(Container), Leaf(Leaf) }

struct Tree {
    nodes: SlotMap<NodeId, Node>,
    root: NodeId,
    focused: NodeId,           // O(1) "what's active" (i3's global `focused` pointer)
    dirty: Vec<NodeId>,        // flat, idempotent list appended to by every mutation,
                                // drained once per render tick (sway's server.dirty_nodes)
}
```

The root is a single `Container` (a "workspace" in i3 terms; multiple workspaces are a
stretch goal). Tree mutation (split, move, close, retype a container as tabbed/stacked)
is pure functions over this structure and is unit tested without tmux, the same way
`state.rs` and `theme.rs` are tested today. Every detach also prunes degenerate
single-child wrapper containers (i3's `tree_flatten`), so unlimited nesting doesn't
silently become unbounded wrapper accumulation.

**Performance rules, not just data shape** (see the research doc for why each one is
safe to rely on):
- Recompute every rect top-down from weights on every layout pass. This is cheap
  arithmetic over a small tree - i3's own position is "correct and simple beats
  incremental," and it's right here too.
- Never issue a `resize-window` (or any other tmux-facing call) for a leaf whose newly
  computed rect equals its cached one. This equality guard, not the ratatui geometry
  math, is where ttree-tile's actual cost lives.
- Skip the render tick entirely when `Tree.dirty` is empty and no leaf's `generation`
  changed since the last draw - an idle tiling view should do zero work, the same way an
  idle wlroots output does.

## tmux control-mode engine

- One dedicated tmux session, created if missing, with `window-size manual` set and the
  previous value saved/restored on exit - the same pattern ttree already uses for
  `mouse` and `set-clipboard` around the preview.
- One tmux window per leaf. `new-window -d -t <session> -P -F '#{window_id}'` to create
  a fresh leaf (detached, so it never steals the terminal); `move-window -s <src> -t
  <session>:` to import an *existing* window from elsewhere on the same server as a leaf
  instead, preserving its scrollback and running process - the mechanism that lets
  ttree-tile tile work that's already running, not just work it spawns itself (see
  "Isolation" below for why this requires staying on the same tmux socket). `kill-window`
  to remove a leaf.
- Every time the layout engine recomputes rects (resize, drag, tree mutation), diff
  against last-known per-leaf sizes and call `resize-window -t @id -x W -y H` only where
  something actually changed.
- A background task owns the control-mode client's stdout: parses `%output %<id> <data>`
  (decoding the `\xxx` octal + `<32` escaping), `%layout-change`, `%window-close`,
  `%exit`, and routes decoded bytes to the matching leaf's parser.
- Input to the focused leaf: `send-keys -H <hex>` for keys, `send-keys -M` (or a raw SGR
  sequence via `-H`) for mouse, translated to the leaf's local coordinates first.
- Flow control (`refresh-client -f pause-after=<n>`) is deferred until the throughput
  spike below says it's needed.

### Isolation: ambient socket, dedicated session (not a dedicated socket)

ttree-tile runs on the **same tmux socket** the user's other sessions already live on,
in **one dedicated session** reserved for it (a fixed, recognizable name, e.g.
`ttree-tile`), not a separate server/socket. This is a deliberate choice, not the
default by omission:

- **A dedicated socket would forfeit the ability to tile pre-existing work.** tmux has
  no cross-server operations - `move-window` and `link-window` only operate within one
  server. If ttree-tile lived on its own socket, it could only tile windows it spawns
  itself; it could never pull in a session (a live Claude Code agent, say) already
  running on the user's normal server. Given ttree's whole premise is unifying view of
  already-running work, that would cut against the point. Staying on the ambient socket
  keeps `move-window`/`link-window` available as the mechanism for grabbing a live
  window into the tree without killing and respawning it (preserving scrollback and
  process state).
- **The dedicated session is still real isolation from the user's other sessions',**
  just at the session level rather than the server level: other sessions are never
  resized or reparented by ttree-tile, and `window-size manual` on this one session
  means the rest of the server's sessions are unaffected by it.
- A `--socket`/`-L` override, mirroring the flag ttree's browser already supports (`tmux
  -L name` / `-S /path`), is a cheap escape hatch for anyone who wants full isolation at
  the cost of "fresh workspace only" - not the default.

**What other viewers actually see**, since a plain tmux client and ttree-tile share a
server: `tmux ls` lists the dedicated session like any other. Attaching to it directly
with plain tmux shows one window at a time, pinned to whatever size ttree-tile last set
via `resize-window` regardless of the attaching client's own terminal size - a client
smaller than that window can force a "too small" state for anyone else attached, the
same class of bug the exploration doc flagged in iTerm2's tmux integration. The existing
`ttree` browser needs no special-casing at all: it already treats every session's
windows uniformly, so it can list and preview any individual ttree-tile leaf through its
normal grouped-mirror mechanism. What's invisible outside ttree-tile's own process in
every case is the i3 *structure* - tmux only ever sees a flat window list; the
split/tabbed/stacked nesting exists in the in-memory tree (and, from M3 on, the saved
layout file), never in tmux itself.

**Multiple ttree-tile instances against the same session is a real conflict, not a
hypothetical.** A tmux window has exactly one size at a time - `window-size manual`
controls how tmux picks that size, it does not give different attached clients
different sizes. Two control-mode clients computing layouts from two different terminal
sizes and both calling `resize-window` on the same windows would fight, each clobbering
the other's rects.

### ttree-tile's own socket: one authority, any number of clients

The fix is a second, ttree-owned Unix domain socket (`~/.config/ttree/tile-<session>.sock`),
separate from the tmux control-mode connection, that splits `ttree-tile` into a
server and any number of clients for a given tiling session:

- The **server** is whichever `ttree-tile` process started first for that session. It
  holds the canonical `Tree` (containers, weights, focus) and the one tmux control-mode
  connection - it is the only thing that ever calls `resize-window` or `send-keys`.
- A **client** is any later `ttree-tile` invocation for the same session: on launch it
  finds the socket already listening and connects instead of starting its own tmux
  control-mode session. It receives the full tree on connect, then a stream of diffs as
  the server applies mutations (split, move, close, retype, focus change), and renders
  that tree at **its own terminal size** - each client recomputes its own rects from the
  shared weights, so two differently-sized terminals each render the same nesting
  natively rather than one being stuck mirroring the other's exact pixels. A client's
  input and mutation requests (focus a leaf, drag a split, close something) go back over
  the socket for the server to apply and rebroadcast.
- The server also relays each leaf's live content: it is the only process with the
  control-mode connection, so it fans `%output` out per-leaf to whichever clients are
  showing that leaf, and turns client input into `send-keys` calls. This is a thin
  coordination layer *on top of* the one control-mode client, not a second multiplexer -
  tmux stays the terminal engine underneath.
- **What this does not dissolve**: a leaf's actual pane content still has only one real
  size, whichever client is currently driving `resize-window` for it. The practical rule
  is that input focus doubles as size authority - the client the user is actually typing
  into drives sizing for the leaves it shows; other connected clients see that leaf
  content slightly mismatched to their own screen until they gain focus. That is an
  honest, workable limit, not a bug to chase - i3 itself has exactly one screen to worry
  about and never faces this at all.
- Build `ttree-tile` in this server-with-a-socket shape from the start (M1), even with
  the socket unused until a second client appears. Retrofitting a client/server split
  onto something first built as a monolith is real rework; building it thin from day one
  is not.

## Rendering / compositor

Ratatui's `Layout` is flat rows/cols and can't express i3-style nesting directly, so the
tree walk is custom: `SplitH`/`SplitV` allocate a rect to each child by weight and
recurse; `Tabbed`/`Stacked` render the focused child in the full rect plus a header (tab
strip, or a stacked title list). Each leaf blits its VT parser's screen into its rect via
tui-term. Chrome (borders, headers, focus ring) reuses `theme.rs`'s existing style
parsing so it matches the user's tmux status-bar colors like the rest of ttree does.

Effects are layered on top with **tachyonfx** (`ratatui/tachyonfx`): dissolve/coalesce
for close/open, a short coalesce over the revealed pane's content for tab and stack
switches (as built: a slide moved the titles and painted default backgrounds black, since
tachyonfx blends `Color::Reset` as black), a pulse for the drag drop-zone overlay. Any
animation that would otherwise require resizing a live PTY every frame instead animates
a per-leaf **frozen buffer** (a `Vec<Cell>` + rect snapshot taken before the animation
starts); the real `resize-window` is sent once, when the animation settles.

## Input & drag-and-drop

Keyboard nav is modeled on i3 (focus by direction, move a leaf by direction, set the new
split's orientation, retype a container as tabbed/stacked, close). The exact keymap is an
implementation-plan detail, not an architectural one - it doesn't affect the data model
or engine.

Mouse: click focuses a leaf. Dragging a leaf's border adjusts sibling weights live
(chrome-only during the drag, exactly like the sidebar's existing separator-drag), with
the real `resize-window` calls sent on mouse-up. Dragging a leaf itself starts a
re-parent: hovering an outer third of a target leaf previews a split in that direction,
hovering the center previews joining the target's tab/stack group (creating one if the
target is a bare leaf); dropping mutates the tree and animates into the new layout.

## Persistence

The container tree (layout kind, weights, and enough per-leaf information - the
originating command, or "shell" - to respawn a leaf that's gone) is saved to
`~/.config/ttree/tile-layout-<name>.toml`. TOML to match `state.toml`'s existing
convention rather than adopting Zellij's KDL. On start, ttree-tile reconciles the saved
tree against whatever windows are still alive in the dedicated tmux session before
spawning what's missing.

## Phased roadmap

| Milestone | Delivers | Gate before starting |
|---|---|---|
| M0 | Workspace split, `ttree-core` extraction, zero behavior change | - |
| M1 | Control-mode client to a dedicated session, built as a server listening on ttree-tile's own socket from the start (unused until M7); hardcoded 2-leaf `SplitH`; keyboard nav only | Spike: independent per-window sizing under one control client (risk 1); input latency of `send-keys` vs. a direct PTY (risk 2) |
| M2 | Full recursive tree, N leaves, weighted resize, open/close a leaf | Spike: `%output` throughput with several busy panes at once (risk 3) |
| M3 | Persistence: save and reload a layout | - |
| M4 | Mouse: focus, border-drag resize, input passthrough to the focused leaf | - |
| M5 | Drag-and-drop re-parenting with the drop-zone overlay | - |
| M6 | tachyonfx animations + frozen-buffer resize | - |
| M7 | Multi-instance sync: a second `ttree-tile` connects to the first over its socket as a client, rendering the shared tree at its own size (see "ttree-tile's own socket" above) | - |

The three spikes are the ones identified in the exploration doc; each is a cheap,
throwaway probe (tens of minutes), not a milestone deliverable in itself.

All eight milestones are implemented. See "Implementation notes" below.

## Testing strategy

- Tree mutation (split / move / close / retype) and rect-from-weights: pure functions,
  unit tested with no tmux, next to the tree module - matching how `state.rs` and
  `theme.rs` are tested today.
- The control-mode line parser (`%output` / `%layout-change` / `%window-close` framing
  and escape decoding): pure, tested against captured fixture lines.
- Everything touching a live control client needs a real tmux server and is exercised
  manually, the same limitation the existing preview already has (per CLAUDE.md).

## Error handling

- A leaf's tmux window disappears out-of-band (killed by another client): detected via
  `%window-close`, the leaf becomes a "dead pane" placeholder showing the exit status
  with an offer to respawn or close it.
- The control-mode client itself exits (`%exit`, or the process dies): the tiling view
  shows a reconnect banner and retries with backoff.
- Two rect recomputations race ahead of tmux's acknowledgment: coalesce to the latest
  rect only, never queue stale resizes.

## Open items intentionally left to the implementation plan

- Arena crate choice for `Tree::nodes` (`slotmap` is the natural fit - typed keys,
  O(1) remove with reuse, no unsafe) versus a hand-rolled `Vec<Option<Node>>` + free
  list to avoid one more dependency. Decide when M1/M2 actually needs the tree.
- Final binary/crate name (`ttree-tile` is a placeholder).
- The exact keymap.
- Whether `ttree` gains a way to jump into `ttree-tile` directly (e.g. a keybind that
  execs it against the same session) versus the two being launched independently.
- VT-parser choice if `vt100` proves too limited on scrollback (evaluate `avt` or
  `wezterm-term` - noted as risk 4 in the exploration doc).

## Implementation notes

Written after building it. Everything above is the design as approved; this
section records what the spikes actually found, the two places the code departs
from the sketch, and the parts of the problem that only showed up once real tmux
was involved.

### What the spikes found

All three ran against a private tmux socket (tmux 3.7c), never the user's
server.

1. **Independent per-window sizing under one control client: confirmed.** Three
   windows in one session with `window-size manual` held 80x24, 40x10 and
   120x40 simultaneously, and the processes inside them saw exactly those sizes
   (`stty size`). One control client received `%output` for all three, including
   the windows that were not active. A separate client attaching at 300x90 did
   not disturb any of them. This is the property the whole design rests on.
2. **Input latency: a non-issue.** A keystroke's round trip through
   `send-keys` and back as `%output` measured 0.26 ms at the median and 0.34 ms
   at p90, against 0.01 ms for a direct PTY. Both are far inside one frame, so
   the control-mode indirection costs nothing a person can feel.
3. **Throughput: 25 MB/s and ~99k `%output` lines per second** from four
   saturated panes, with the control client's memory flat at 6.8 MB. Flow
   control (`refresh-client -f pause-after=N`) does throttle when asked. The
   conclusion shaped the code: output is parsed on the reader task and written
   straight into the matching pane's screen, with no intermediate queue, so a
   burst cannot grow memory while the renderer is behind. `%pause` is handled
   and resumed rather than left to tmux.

### Where the code departs from the sketch above

- **The VT parser and its `generation` counter are not fields on `Leaf`.** They
  live in a side table keyed by pane id (`terms.rs`). The tree has to serialize
  for the layout file and for the snapshot a follower receives, and a terminal
  screen can travel in neither. The generation guard behaves as specified; only
  its storage moved. It also earns a second job: a frozen frame is discarded the
  moment its pane's generation moves, so a drag can never show stale output.
- **Followers receive full tree snapshots, not diffs.** The spec says "a stream
  of diffs". Structural changes are user-paced and a tree is a few kilobytes, so
  a snapshot per mutation costs nothing measurable and cannot desynchronize,
  which a hand-rolled diff format could. The stream that genuinely needed to be
  incremental is pane output, and that has its own binary frame kind. A
  follower that falls behind is repainted from `contents_formatted` rather than
  being sent a byte stream with a hole in it.

### Things only real tmux revealed

- **Attaching is itself a command.** A control client receives an unsolicited
  `%begin`/`%end` block before any command of its own. Matching replies FIFO
  without accounting for it shifts every reply by one, which surfaced as
  `new-window` returning what `list-windows` had been asked for. `attach` now
  waits for that block to pass before returning.
- **The control stream is bytes, not text.** tmux escapes only bytes below
  `0x20` and the backslash itself (as `\ooo` octal); UTF-8 continuation bytes
  and `0x7f` pass through raw. Reading lines as `String` corrupts any non-ASCII
  output, so the client parses `[u8]` throughout.
- **A control client's stdin must stay open.** Closing it ends the client
  immediately, which is easy to miss when driving one from a script.
- **`%output` is keyed by pane, not window**, so the engine keeps a pane-to-leaf
  mapping even though the tree is one window per leaf.
- **An application's mouse-mode request does reach a control client**, live,
  which is what makes forwarding clicks to the program in a pane work at all.

### Changed after first use

The spec left the keymap to the implementation, which first used `Alt` as the
tiling modifier, i3-style. In practice a Wayland compositor (niri) claims `Alt`
before the terminal ever sees it, so the modes were reworked to mirror ttree's
own tree and preview instead: ttree-tile starts in a normal mode where plain
keys are commands, `Enter` goes into the focused pane, and the tmux prefix
(`prefix d`) comes back out. `Alt` survives only as an alias. Because commands
became single letters, closing a pane now asks for confirmation.

ttree's left tree pane was also carried over, as a sidebar with two views
swapped by `Tab`: the workspace's container tree (its highlight is pane focus)
and the tmux server's sessions and windows (where `Enter` imports one). It is
shown by default, and its visibility, width and view persist in the layout file.
The sessions view is the only thing in ttree-tile that polls, every few seconds
and only while it is on screen, so the idle-CPU guarantee for the default view
is unchanged.

Two parts of the error-handling section changed with use as well. A pane whose
window disappears no longer stays as a "dead pane" placeholder offering respawn:
it closes, the way a tmux window does when its process exits, and ttree-tile
exits when the last one goes. And a dropped control connection is reattached
only when the session still exists. Otherwise the workspace has ended (the
control stream cannot tell a killed server from a last shell exiting), and the
saved layout brings the panes back on the next start instead of in-process.
Two tmux behaviors surfaced along the way: a client whose session is destroyed
is moved onto another session unless `detach-on-destroy` is on, and
`resize-window` silently sets `window-size manual`, so restoring on exit has to
re-fit windows before putting options back.

Converting an existing tmux session, which the spec only touched through
`move-window` import, also landed. Adopting a session in place already worked;
the gap was windows split into several tmux panes, which a leaf can only show
one of. `--unpack` (or `u` on a tile) reads the window's `#{window_layout}`,
moves every pane but the first into its own window with `break-pane` (no
process restarts; pane ids survive), and grafts the parsed layout into the tree
with tmux's proportions as weights. The one layout detail worth recording: the
number after a cell's position is the numeric pane id, not the pane index.

### Testing

Three layers, described in `CLAUDE.md`: pure unit tests for the tree, layout,
hit testing, keymap, protocol and persistence; live-tmux tests driving the
engine; and PTY tests driving the real binary, which is the only way to check
the compositor, the mouse and multi-instance following. Every tmux-touching
test runs on its own private socket and cleans up after itself.

### Left undone, deliberately

- **Multiple named workspaces** remain the stretch goal the spec called them.
  `--session` gives one workspace per tmux session, which covers the same need
  more coarsely.
- **A leaf whose tmux window holds more than one pane** (someone split it with
  plain tmux) composites only the active pane, and says so in the leaf's title
  rather than pretending otherwise.
- **`ttree` gaining a key that execs `ttree-tile`** is still open; the two are
  launched independently.
