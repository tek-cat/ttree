# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
cargo build                  # debug build
cargo build --release        # release build
cargo install --path .       # install ~/.cargo/bin/ttree, the only binary
                             # (do this after every code change)
cargo check                  # fast type-check without linking
cargo test --workspace        # unit tests
cargo fmt --check             # what CI runs (formatting gate)
cargo clippy --workspace --all-targets --locked -- -D warnings   # what CI runs
```

Lint with that exact clippy line. A bare `cargo clippy` skips test code, so it
passes on things CI fails.

Tests come in three layers.

**Pure unit tests**, `#[cfg(test)]` beside the code they cover and needing no
tmux: the input layer (SGR mouse encoding, the forwarding gate, the OSC 52
scanner, key encoding) in `ttree-core/src/input.rs`, the control-mode protocol
in `ttree-core/src/control_mode.rs`, style parsing in
`ttree-core/src/theme.rs`, and most of
`ttree-tile`: the container tree, layout arithmetic, hit testing, the keymap,
persistence, IPC framing, and the input handling in `app.rs` (driven through a
fake workspace, so clicks and keys are tested without a terminal).

**Live-tmux tests** in `ttree-tile/tests/live_tmux.rs`, which drive the engine
against a real tmux server.

CI also runs the whole suite against tmux 3.2a through 3.8a, each built from
source, with no UTF-8 locale. New tmux formats or output parsing should hold
on the oldest of them. Testing on every push lives in GitHub Actions
(`.github/workflows/ci.yml`, on the GitHub mirror), which is free for public
repos; GitLab's free tier has a monthly compute quota, so `.gitlab-ci.yml`
runs only on version tags (tests as the release gate, then the builds) plus
`pages` on main. Push main to both remotes.

**PTY tests** in `tests/pty_e2e.rs`, which run the real binary inside a
`portable-pty` pair and read its screen back through a vt100 parser. This is
the only way to check the compositor, the mouse, and multi-instance following.
They live in the root package, not in `ttree-tile`, because
`CARGO_BIN_EXE_ttree` only exists for the package that owns the binary.

> **Never test against the user's tmux server.** Every tmux-touching test
> creates its own private socket (`tmux -L ttree-tile-test-…`), kills that
> server when it finishes, and removes the socket file. They also point
> `XDG_CONFIG_HOME` at a temp dir so saved layouts and coordination sockets stay
> out of the real `~/.config/ttree`. Follow that pattern for anything new:
> resizing or killing a window on the ambient socket would disturb work the user
> has running.

## Architecture

ttree is a Cargo workspace with three crates, all on ratatui + tokio:

- **`ttree-core`** (lib): the tmux **control-mode** client
  (`control_mode.rs`), the guarded mutating commands (`actions.rs`), socket
  selection (`tmux_socket.rs`), the
  tmux-status-bar theme, config-directory resolution, the terminal
  input-encoding layer (SGR mouse encoding, the forwarding gate, the OSC 52
  scanner, key encoding, the tmux-prefix matcher), and the DEC line-drawing
  translation every pane's output passes through (`charset.rs`).
- **`ttree`** (`src/`): the only binary, and 59 lines of it: `src/main.rs`
  parses the tiling options and calls `ttree_tile::app::run`. Up to 0.2 the
  rest of this crate was `ttree browse`, the session tree with a live
  embedded-PTY preview; the `browse-final` tag is the last commit with it.
- **`ttree-tile`** (lib): an i3-style tiling manager for live tmux windows,
  built to `docs/superpowers/specs/2026-09-12-i3-tiling-design.md`. Every
  feature lives here; the binary crate is an entry point and its pty tests.
- **`public/`** is a static GitLab Pages site, deployed by `.gitlab-ci.yml`
  and unrelated to the Rust build.

### ttree-tile

tmux stays the terminal engine; ttree-tile is a compositor over it. One
control-mode client streams `%output` for every pane in the dedicated session
at once, an in-memory container tree decides where each pane goes, and
`resize-window` is the only thing that changes a pane's shape. Panes therefore
outlive ttree-tile, and any plain tmux client can still attach to one.

- **`tree.rs`** - the container tree: a slotmap arena with typed keys, display
  order separate from focus order, weights as the persisted truth with rects
  recomputed top-down every pass, and a flat dirty list. Splits, moves, closes,
  retypes, resizes, drag re-parenting and wrapper pruning are pure functions.
- **`engine.rs`** - the one place that talks to tmux. `Engine::apply` is the
  single mutation entry point, and `push_sizes` issues `resize-window` only for
  leaves whose rect actually changed.
- **`terms.rs`** - per-pane vt100 screens keyed by pane id, fed straight from
  the control client's reader task, plus the `Wake` the render loop waits on.
  Each can hold a history view drawn in its place.
- **`copy.rs`** - the mouse selection inside a pane: which cells it covers and
  the text they hold.
- **`history.rs`** - the wheel over a pane: the forward-or-scroll decision,
  offset clamping, and the `capture-pane` commands and replies, as pure
  functions.
- **`render.rs`** / **`hit.rs`** - the custom tree walk that draws splits, tab
  strips and stacks, and the shared geometry the mouse hit-tests against.
- **`paste.rs`** - OSC 5522 paste events: reassembling the packets from
  crossterm keys, the offer-and-read state machine, and saving a pasted
  image to a private file whose path is pasted.
- **`keymap.rs`** - two modes: normal mode
  (the default, plain keys are commands) and interactive mode (`Enter` in,
  `prefix d` out, keys go to the pane). One command table serves both.
- **`tmux_layout.rs`** - parses tmux's `#{window_layout}` string (`{}` side by
  side, `[]` stacked, trailing number = numeric pane id, not index), which
  `Tree::graft` turns into containers when a split window is unpacked.
- **`sidebar.rs`** - the left pane's four views (workspace container tree,
  the server's sessions for importing, the saved snapshots, and the
  workspaces), and the `/` filter over them, as pure row builders.
- **`workspaces.rs`** - listing the sessions ttree-tile tiles (by their
  `@ttree_tile_workspace` marker, in name order), and the pure decisions
  around them: which one a number key or `m`'s answer names, and when a switch
  is refused.
- **`app.rs`** - terminal setup and the event loop, with input handling written
  once for both roles.
- **`ipc.rs`** - ttree-tile's own Unix socket: the first instance for a session
  is the authority and holds the only control connection; later instances follow
  it, rendering the shared tree at their own terminal size.
- **`fx.rs`** - tachyonfx transitions and the frozen frames that keep a drag
  from resizing live PTYs per frame.

`ttree-tile` is a library only: `app::run` takes an already-parsed
`app::Options` (a `clap::Args` struct, flattened into `ttree`'s only command,
so every flag `ttree` takes is a tiling flag), and the engine can be driven
directly by tests without going through a command line at all.

### Key design decisions (ttree-tile)

- **One binary, one mode.** Tiling is what `ttree` does, so there is nothing
  to dispatch on: `Options` is flattened straight into the top-level command
  and `main` is a parse and a call. `ttree browse` and `ttree tile` are
  refused by clap rather than quietly tiling as though the word had not been
  typed. Up to 0.2 `browse` was the session tree with its own terminal setup,
  its own panic hook and its own state file, sharing nothing with tiling but
  `ttree-core` and the process; 0.3 removed it, everything it did with
  sessions being the sidebar's sessions view, and previewing a session you
  have not imported the one thing that went with it.
- **One authority.** Only the first instance for a session holds a tmux control
  connection, so only one process ever calls `resize-window` or `send-keys`. A
  tmux window has exactly one size at a time, so two instances computing layouts
  would fight; later instances connect over `~/.config/ttree/tile-<session>.sock`
  and send requests instead. Input focus doubles as size authority.
- **Ambient socket, dedicated session.** ttree-tile runs on the user's normal
  tmux server so `move-window` can import already-running work, and isolates
  itself at the session level with `window-size manual` (restored on exit,
  including from the panic hook). `-L`/`-S` are the escape hatch. Inside tmux
  the ambient server is resolved once from `$TMUX` and passed as `-S` to every
  command, because the control client must clear `$TMUX` to attach and would
  otherwise reach the default server while everything else reached this one. A
  socket in tmux's own directory keeps the slug of its `-L` name, so the same
  server seen from inside and outside tmux shares one layout and one authority.
- **Weights, not rects.** Weights are the state; rects are recomputed from them
  top-down every pass, and the equality guard on each leaf's cached rect is what
  keeps tmux calls proportional to real change rather than to frames.
- **One equalization rule.** A pane added to a split (by splitting, dropping
  or moving) gets the average of its siblings' weights, and everything is
  renormalized: untouched panes stay even, resized ones keep their ratios.
  Swapping a wrapper for its lone child uses `replace_child`, never detach then
  attach, because the renormalization in between silently shrinks the child.
- **Chrome geometry lives in one function.** `tree::content_rect` is what both
  the engine (sizing tmux windows) and the renderer (drawing content) use; if
  they disagreed, every pane's content would be offset from its own frame.
  `tree::group_body` is the same rule one level up, for what a group's header
  leaves its children.
- **Deferred resize.** A border drag updates weights and draws frozen frames,
  and tmux hears one `resize-window` per pane on release. A frozen snapshot is
  discarded as soon as its pane writes, so it can never show stale output.
- **Normal mode first, and no modifier required.** Compositors such as niri
  claim `Alt` before the terminal sees it, so commands never need `Alt`. In
  normal mode `Alt+key` means the key; in interactive mode every `Alt` chord
  goes to the pane (it once ran commands there, so `Alt+b` split the pane
  instead of moving back a word), and the prefix is the only way to a command.
  After the prefix, a key with no command is sent as prefix then key.
  Because commands are plain letters, the destructive one (`x`, close) asks
  first, and the harmless one (`q`, quit) does not: quitting leaves every pane
  running in tmux.
- **Panes close with their process, and the workspace ends with its session.**
  A shell exiting arrives as `%unlinked-window-close`, but so does a window
  that was just imported (its old session died), so a close notification only
  triggers a re-read of the window list; a pane closes when its window is
  really gone.
- **`%exit` looks the same however the connection ended**, so after one the
  engine asks tmux whether its session still exists: yes means reattach, no
  means the workspace is over (last pane exited, session killed, or tmux died)
  and ttree-tile exits. The saved layout respawns panes on the next start.
  `detach-on-destroy on` is set on the session because otherwise tmux moves a
  client whose session died onto another session, which would have been one of
  the user's own.
- **Unpacking reads the layout before moving anything.** `u` / `--unpack` read
  a window's `#{window_layout}`, then `break-pane -d` every pane but the first
  into its own window (pane ids, processes and scrollback survive), list the
  windows to learn where each pane went, and graft the parsed layout into the
  leaf's slot with tmux's proportions as weights.
- **A container's name is ttree-tile's own.** `,` on a selected container
  (`a` climbs to one) sets `Container::name`, which `Container::label` puts
  where `splitv (2)` was, in the frame titles, the tab strip, the stack titles
  and the sidebar, with the child count still after it because that is what
  says how much a group is hiding. Nothing in tmux holds it, so it lives in
  the tree, travels to followers inside the tree snapshot and is saved in the
  layout file and in snapshots (`#[serde(default)]`, so older files load). An
  empty name clears it. `Tree::set_name` answers whether the node was a
  container at all, which is how `Action::Rename` tells the two kinds apart:
  a container is named in `engine::arrange`, the tree-only half, like every
  other tree change, and only a pane's name falls through to `Engine::apply`
  and tmux. While the container half lived in `apply`, one action mutated the
  tree from two places and no app-level test could watch the half that needs
  no tmux.
- **A pane's name is its tmux window's name.** Renaming (`,`) runs
  `rename-window -- <name>`, which also turns `automatic-rename` off for that
  window, and the `%window-renamed` notification keeps the leaf title in step.
  A ttree-tile-only label would be overwritten the next time tmux auto-renamed
  the window. An empty name sets `automatic-rename on` again.
- **A Claude Code window is named after its session.** Every window adopted or
  created gets an `automatic-rename-format` (`tmux_tile::name_format`) that
  takes the session's name out of the title Claude Code sets (`✳ waymux`),
  and otherwise is the user's own global format. tmux does the renaming, so
  it is the window's real name everywhere, `/rename` is followed, a name given
  with `,` (which turns `automatic-rename` off) wins, and nothing here has to
  watch titles. `set-option -o` leaves a window's own format alone, and it
  stays on the window at exit, like its key. Setting `automatic-rename` to
  what it already is makes tmux name an idle window at once. Never `if-shell`
  (or anything else that runs a second command) over the control connection:
  the inner command answers with a reply of its own, and every reply after it
  is matched to the wrong request, which showed as blank panes.
- **Reattaching is automatic, restoring is manual.** The layout file
  (`tile-layout-*.toml`) is saved automatically and holds only the
  arrangement and each pane's key, so quitting and starting again reattaches
  to what is still running; a pane whose window is gone is dropped, never
  respawned. A named snapshot (`snapshots/<name>.toml`, shared by every
  workspace) is written only by `S` and read only when one is picked from the
  `R` list: it adds each pane's directory (`#{pane_current_path}`) and
  foreground argv (from `/proc`, via the pane pid's `tpgid`), captured at that
  moment rather than polled. `restore.rs` turns an argv into a command only
  through a user rule in `tile.toml`, run as `sh -c 'set -m; ...'` argv so the
  user's shell syntax never matters. Both files are written `0600`, and
  `tile.toml` is refused if group- or world-writable.
- **Window ids are not identities.** tmux numbers windows from `@0` again
  after its server restarts, so each window carries its pane's key in the
  `@ttree_tile_key` user option and a saved pane is matched on id and key.
  `tag_window` queues that option with `ControlClient::send` and something
  then waits: `Engine::settle`, once, before anything can save the key. Both
  halves matter. A queued command only sits in the writer task's channel, and
  the layout is written from the tree, so a file can claim a key tmux has not
  stored; the next start reads the window, finds none, calls that pane gone
  and appends its window at the root instead of putting it back. And the wait
  is one reply for a whole list rather than one per window, because the
  connection is FIFO and a workspace of twenty untagged windows would
  otherwise start with twenty round trips in a row. `settle` already covered
  the ordinary ways out (quitting, a signal, a workspace switch), but nothing
  covered a client that simply stops: a panic, a SIGKILL, or a test dropping
  the engine, which is how this surfaced as a rare
  `a_saved_layout_comes_back_and_reattaches_to_the_same_windows` failure.
  Its shape (`0.17/0.50/0.33` where a nested pair had been) is one leaf
  re-appended, and both of its assertions now print every window and its key,
  because that is what the diagnosis turned on. The rule for anything whose
  effect is later persisted: wait for it, or do not save it.
- **Signals quit the way `q` does.** SIGTERM, SIGHUP (the terminal closed) and
  SIGINT are `tokio::signal` streams in the same `select!` as input, so they
  take the one exit path: last capture, save, `Bye` to followers,
  `Engine::shutdown`, terminal restore, then exit 143/129/130. A draw that
  fails because the terminal is gone also breaks to that path rather than
  returning past it. At startup both roles turn focus reporting off and clear
  the alternate screen before the first frame.
- **Restore order matters.** `resize-window` sets `window-size manual` as a
  side effect, so the exit path runs `resize-window -A` on every window before
  restoring the session's options, never after.
- **A press owns the pointer.** The pane a mouse press went to gets the drag
  and release that follow, clamped into its content, before the sidebar or
  hit testing see them; otherwise a selection dragged past the pane's edge
  never ends, because its release is dropped elsewhere.
- **A wheel burst is one event.** Touch scrolling on a phone sends notches
  faster than the loop draws, so by the time one is handled the next few are
  already queued. `handle_input` takes the run of identical notches (same
  direction, same place, same modifiers) waiting behind the first and hands
  the count on, so the work happens once for the distance covered: one write
  holding a report per notch, one history step of `STEP * notches`, one move
  of the sidebar's selection. The program reads exactly the stream it read
  before, since the reports are the same bytes in the same order; what it
  cannot get any more is half a report while the rest of the burst is still
  arriving, which is what put `65;46;5M` in a pane's prompt. The history case
  is the one that was visibly broken: only one capture is out at a time and a
  step meanwhile is dropped, so a flick used to scroll about as far as a
  single notch. The event that ends a run cannot be put back on the channel,
  so it is handled in the same pass, in order.
- **History is captured, not copy mode.** A wheel over a pane whose program
  did not ask for the mouse scrolls the pane's tmux history. tmux's copy mode
  cannot show it here: a control client gets only a program's bytes in
  `%output`, never tmux's drawing, so a pane in copy mode sends nothing. Each
  step asks `#{history_size}` and then `capture-pane -p -e -N -S -<offset>`
  for exactly the rows the pane shows, over the control connection, into a
  `vt100::Parser` of its own that is drawn in place of the live screen, with
  `[history -N]` in the title. The offset is clamped before capturing, because
  a start above the oldest line returns one line rather than the top
  screenful. One capture per pane is out at a time (a step meanwhile is
  dropped), and nothing polls. Live output keeps going into the real screen
  underneath. Offset 0, `Enter`, any input sent to the pane, a resize or a
  reseed drop the view. History stays with the authority: `capture-pane`
  needs the one control connection, and the view is per viewer, so serving
  followers would mean a view per follower on the authority and a screen
  shipped back per step. A follower's wheel over such a pane leaves it on the
  live screen and says in the bar where scrolling works.
- **A drag the program did not ask for selects.** A press inside a pane goes
  to the program only if `should_forward_mouse` says so; when it does not, the
  press starts a `copy::Selection` in `UiState` instead, and the drag and
  release that follow reach it through the press's pointer ownership. The
  selection is viewer-only: drawn by reversing its cells over the pane, never
  sent to tmux or to other instances. On release its text comes from
  `vt100::Screen::contents_between` on the screen the pane shows (the history
  view when one is open), trailing blanks trimmed per row, and goes to the
  clipboard as OSC 52 (`c;` plus base64, from `ttree_core::base64`, since the
  workspace has no base64 crate) through `Terms`' clipboard sink, which is the
  terminal ttree-tile runs in and a collector in tests. The next click or key
  clears it. A frame drag and `Alt`+drag still re-parent, and a follower
  selects and copies from its own copy of the screen.
- **A nested group's header goes under the row that names it.**
  `Tree::header_rows` builds a group's chrome as a list of bands (a tabbed
  container's strip is one band, a stacked container's titles are one each),
  folding a nested group's rows in under its own row and indenting them by
  depth. Before that, a group's rows started at the top of its own rect, so a
  tabbed pair that was the second of three stacked panes drew its strip below
  the third one's title, a gap away from its name. **In a stack, every group
  is expanded, open or closed**: a tabbed group's row *is* its strip
  (`Tree::push_strip`), with no row naming the group above it and no indent,
  since a name row with the strip hung under it said the same thing twice,
  and a nested stack's rows hang under its name. Nothing inside a closed
  group is marked open (`Tree::shows` is true only when every group above is
  showing that branch), and only the open row gets the loop's arrow. This
  used to open out only the child on screen, which made the header change
  height as the selection moved along a stack holding groups and resized
  the pane below; now the rows are the same whichever is open, and any pane
  in the list is one click away. A strip does the same: every tab that is a
  group hangs its rows under its own name, the lists side by side, each
  running to one column short of the next and the last to the strip's end,
  and the strip is as tall as its longest list (`Tree::push_strip`). Only
  the open tab's used to hang there, so moving along the strip swapped one
  list for another. Because the lists share rows, the header's height is
  its deepest row rather than its count of lines, and anything that cut the
  lines to the rows drawn filters on `y` instead of taking the first few.
  When the open row hangs under a strip, the loop meets the strip row
  (`render::open_line`): a line out of one list to the box's side would run
  through the lists beside it, so the open row is marked by its name's
  strength alone.
  `header_hoisted` says whose rows they are: a group whose
  rows were folded into the list above draws none of its own, so
  `Tree::header_height` gives it zero and its whole rect is content. The
  layout, the renderer and the hit test all read that one list, so a click
  lands on the row it looks like.
- **tmux's command prompt is ttree-tile's own.** A control client is sent the
  programs' bytes and never tmux's drawing, so tmux's `:` prompt can no more
  appear here than copy mode can. `:` (and `prefix :`, which is how tmux
  reaches it) asks for one command and runs it over the control connection:
  its first line of output is the note in the bar, an error is the note
  instead, and the window list is marked stale afterwards because a command
  can add or kill windows, so one that does is adopted rather than staying
  invisible. A command holding a line break is refused whole rather than
  running its first half, since control mode would take the rest as a second
  command. Before it runs, `guard.rs` classifies what the line would end, and
  a destructive one is put as the question `x` asks before closing a pane:
  `kill-session` with no target names this workspace and how many panes are in
  it, `kill-server` says it reaches every other session on the server too,
  `respawn-pane` only with `-k`, since without it tmux refuses a pane that
  still has a process. Asked, not refused, because this is tmux's prompt and a
  prompt that will not run tmux's commands is a lie. Matching is the whole
  difficulty: tmux resolves a command from its full name, from an alias
  (`killp`) or from any unambiguous prefix (`kill-ses`), and takes `;` as a
  second command, so the guard splits the line and counts every prefix, which
  over-matches (`k` is a prefix of all four `kill-*`) in the one safe
  direction: over-matching costs a keypress and under-matching costs somebody's
  build. The guard is in the UI, not the engine, because a confirmation is a
  thing only the instance holding the keyboard can obtain; a follower asks its
  own user and forwards the same `RunCommand` on a yes. The session ending is
  still handled the way any other ending is: `%exit` arrives, the layout is
  saved, and ttree-tile says the workspace is over.
- **No marker in front of a header row.** A tab reads like a stack row: a
  space off the line and then the name, with the child on screen at full
  strength (in the active color when focus is in the group) and the rest
  faint. Every row used to start with `▾` for the child on screen and `▸`
  for one that was not, which put an arrow in front of every name in every
  header and said again what the name's own style says. A header has no
  arrows at all now: in a stack the loop's line runs into the open row, and
  otherwise the style is all there is, which a theme with little contrast,
  or a screenshot of one, can lose.
- **A group is one square box, and its loop runs into the open row.** A
  group's header rows and the frame around its body are one line: `┌` where
  its first row starts, down the left past every row of the list, `└` along
  the bottom, and up the right side, which climbs to the open row and turns
  into it as a plain line (it ended in a `◂` once, the last arrow in a
  header, and went with the markers). Rows
  above the open one are outside the loop and rows below it inside, so moving
  along a stack moves the loop with it. A strip that is the top of its box is
  the top edge, `┌─ nvim ──── claude ─────┐`: no arrow on either side of a
  name, the line running straight on after every one, since an arrow after
  the name said what the marker before it did, and the marker said what the
  name's style does. A
  strip nested in a list is a row like any other and gets
  the loop. The loop runs into the innermost open row, which names what the
  body shows. This replaced a rounded stroke that spiralled out of the list
  into a body inset one column, with the pane drawing a titled edge of its
  own inside it; the inset column and the title rule are both gone.
  **The open row is the pane's top edge.** When the chain of groups a group
  opens out into ends at a single pane (`Tree::merges_top`), the last header
  row doubles as that pane's top, so `Tree::header_height` reserves one row
  fewer than `Tree::header_extent` draws, and the pane draws no title of its
  own (what its title adds to the name, such as `[history -N]`, goes at the
  right end of that row). A group opening onto a split gives each
  of its panes a box of its own with its own title,
  `├ nvim ──┐┌ claude ──┤`, since the open row names the group and not them.
  **Panes in a group are boxes, and the line breaks between them.** Two
  panes meeting draw both their edges, a pane above closing with `└──┘` and
  the one below opening with `┌ fish ┐`, as panes outside a group always
  have; this replaced shared dividers (`┬`, `┴`, one rule between two panes),
  which read as one seamless surface. A nested group is a box of its own too
  (`Tree::draws_box`: every group but one folded into the list above it).
  The group's box is only the header's line, the loop, and the box of a
  single pane it opens onto; opening onto a split, its sides are the sides of
  the panes along them. **Lines join by union.** A pane directly under a
  header, or a nested box's first row there, takes the header's line into its
  corner: `render::join` adds each piece's arms to whatever the cell holds
  and `render::reaches_down` says whether the line above comes down into it,
  so the corner comes out `├` or `┤` without the pane knowing what is above.
  A pane with no group
  over it is untouched, its own `┌ title ───┐` box and all.
- **The header marks, it does not fill.** Nothing in a header carries a
  background at all, not even one flat block: it is lines and names on the
  terminal's own background, the same as the box under it. A `bar_bg` block
  stood apart from that box, and where the last row doubled as the box's top
  edge it ended a cell short of the corner. The row on screen is
  marked by its name's strength alone (never bold and never a heavy branch: a bold name,
  or a `━` in front of it, on every open row made each level of nesting
  shout), and everything else is the theme's own foreground
  made faint. Filled rows made three nested levels read as three equally loud
  bands, with the innermost the hardest to find, which is backwards. Faint
  rather than a grey of ttree-tile's own, because these colors are the user's
  tmux status colors and a fixed grey fights half of them. There is no `▌` in
  front of the open row any more: the box's left side runs down that column,
  and the box is what says where the keys are, taking the active color for
  its whole length (header rows included) whenever focus is
  anywhere inside the group. Names
  stay at full strength; structure does not.
- **A pane in a group is titled one level in.** At its box's corner, a pane
  at a group's left edge was titled left of the row naming its group
  (`├─ splitv (2)` over `┌ claude`), reading as a level up.
  `render::nested_title_x` starts every pane title in a group
  `HEADER_INDENT` further in from its corner, with the edge running up to it
  (`┌─── claude`), so two panes side by side read alike, and keeps a pane at
  the group's left edge one indent in from the open row's name however deeply
  that row is nested. It costs no content columns, which insetting the boxes
  themselves would, at every level, on a phone.
- **Tabs are packed, not stretched.** `Tree::tab_spans` gives each tab the
  width of its own name (a space, then the name) with the five columns
  of `TAB_SEPARATOR` between, rather than an equal share of the strip. The
  join is a space and `────` on to the next tab's own space, with no arrow
  back at the tab before it (there was one, `◂`, and it doubled every
  marker, which went too). A
  line rather than a `·`, because the strip hangs off the same line
  everything else in a header does and a dot broke it into pieces. Equal shares put a lake of columns between a
  tab and its name and threw the rows nested under a tab half a screen from
  it. When they do not all fit, the strip scrolls by exactly enough to keep
  the open tab whole, so the one in use is never the one cut off, and a tab
  scrolled off keeps no columns rather than a sliver. The join belongs to
  neither tab, which is why a click on it picks nothing. Two things follow
  from the width being the name's own. It is
  measured in columns (`unicode_width`), not chars, or a CJK window name draws
  wider than the span it was given and a click lands on its neighbour. And a
  tab clipped on the left keeps its *tail* columns, so `draw_tab_row` draws
  its tail there: its head in those columns read as a whole tab that was not
  the one being pointed at. A join cut part way does the same
  (`Tree::tab_joins`, measured with the tabs' own scroll offset): before, a
  join was drawn only after a tab still on screen, so a cut landing inside
  one left its remaining columns blank. A sweep test checks that tabs and
  joins tile the strip at every width with no gap, overlap or overrun.
- **A nested row hangs off its own branch.** Every header row is a branch
  glyph, a `─` carrying the eye into the name, and then the text, a space and
  the name, which is the two columns of `tree::HEADER_INDENT` between the
  stroke and the text. A
  nested group's branch sits in the column its parent row's text began in, so
  the nesting is drawn rather than counted out in blank columns, and the
  levels above it keep their own verticals through the rows in between
  (`render::draw_trunks`), or an indented row would hang off nothing. `Guide`
  is decided where the rows are built, since that is the only place that knows
  whether a row opens its group's line (`┌`, or `├` when it sits right under
  another group's header and takes that line into its corner), carries it on (`├`), or is the last of a
  nested level and ends it (`└`). Branches are light whichever row is open;
  the name's strength, and the loop's line running into it, say which one is.
- **What is reserved and what is drawn are one walk.** `walk_header` emits
  the rows; `header_lines` collects them for the renderer and the hit test,
  `header_rows` counts them for the layout. Counting a second way drifted
  twice: once over a row of its own that the header used to close with, and
  again when the walk learned to stop (a group with fewer columns than its
  indent draws nothing), which at phone widths reserved rows nobody drew and
  left a blank band above the pane. A drawing test cannot see a row that is
  not drawn, so the guard test compares the two directly, at ten sizes
  including 1 and 2 columns wide and 1 and 2 rows tall. What it compares is
  `header_extent`, the rows drawn; `header_height`, the rows reserved, is one
  less when the last row is also the pane's top edge.
- **A tab strip is not a pane.** Tabbed and stacked containers give the whole
  body to one child; hidden children get a zero-size rect, which is also why
  they cannot be clicked or resized.
- **Groups are left at their edge.** Moving the first or last child of a tabbed
  container left/right, or of a stacked one up/down, puts it beside the group:
  a sibling when the group's parent runs along that axis, otherwise the group
  is wrapped where it stands in a new split holding it and the moved node
  (a tabbed root included, where the general move rules found nothing to move
  along and did nothing). Moving back re-enters as the nearest tab through the
  general rule, so the two moves undo each other.
- **One-tab groups persist.** `prune` keeps a tabbed or stacked container with
  one child, since it is still a group on screen to move panes back into; plain
  split wrappers are still pruned, including a one-tab group retyped to a split.
  Moving a group's only child, in any direction, dissolves the group into its
  slot with `replace_child` and does nothing else on that press. A split of a
  one-tab group's pane wraps the pane inside the group rather than retyping it.
- **The selection can be a container.** `Tree::focused` is any node: `a` climbs
  to the parent (i3's focus parent, stopping at the root) and `d` goes back
  down the focus order. Moves, splits, retypes, resizes and closes act on
  `focused`, so a selected container acts as a whole; input, paging and `Enter`
  use `focused_leaf()`, and `,` and `u` answer a container with a note because
  only a pane has a tmux window. `engine::arrange` is the tree-only half of
  `Engine::apply`, so which node each action acts on is unit tested. Start-up
  and `reconcile` select a pane, never the root a fresh tree is focused on. A
  selected container is drawn as an outline (the box-drawing cells on its edge
  in the active color) with its panes unfocused, and the selection reaches
  followers inside the tree snapshot. `a`/`d` are normal-mode only: inside a
  pane those keys, and Alt+d, are the program's.
- **One filter rule for every sidebar view.** `/` narrows the rows with
  `fuzzy-matcher`, and a matching row keeps every row
  above it with a smaller depth, which is its containers or its session in any
  view. Rows are filtered inside `sidebar_rows`, so drawing, clicks, the cursor
  and scrolling agree. Each edit moves the selection to the first row that
  matches the query itself (a pane before a container in the workspace view)
  unless the selected row still matches, so nothing acts on a hidden row.
  While typing, letters are the query; `Enter` stops typing and then does what
  `Enter` does in that view, and `Esc` clears the filter before it means
  anything else. The filter is not persisted, and a view change drops it.
  The wheel over the sidebar moves its selection in every view; in the
  workspace view the highlight is `Tree::focused`, so a notch
  asks for `FocusNode` on the next row, and nothing at either end.
- **The sidebar's state lives in `sidebar::Prefs`.** Shown, width, view,
  folded sessions (`collapsed`, a `BTreeSet` of session ids so an unchanged
  sidebar writes the same file) and the sessions view's cursor (`browse`) are
  saved in the layout file, every new field with a serde default so older
  files load. One live cursor (`UiState::browse`) serves the sessions and
  snapshots views; `remember_browse` copies it into the prefs only in the
  sessions view, since the snapshots list is re-read on every open. A
  follower has no layout file to read them from, so every tree snapshot
  carries the authority's prefs and a follower adopts only the first one's
  (`ClientWs::got_prefs`); later snapshots keep sending them and are ignored
  for it, so a follower's own changes stick.
- **Sessions are managed through ttree-core's guarded actions.** The sessions
  view's `n`, `r` and `x` become `Action::NewSession`, `RenameTarget` and
  `KillTarget`, so a follower forwards them and only the authority runs tmux.
  The engine calls `ttree_core::actions::Actions::*_on` with its own
  `TmuxSocket` (the plain forms run bare `tmux`, which is the default server,
  not necessarily this one), so every target is a checked `$id` or `@id` and
  never a name tmux would resolve by prefix. Killing the workspace's own
  session is refused in the view with a note and again in the engine.
- **Attaching hands the terminal over and takes it back.** `A` only records
  the session in `UiState::attach`; the loop, which owns the terminal, does the
  rest. Inside tmux on the same server (`own_pane` is set) it runs
  `switch-client` and touches nothing. Otherwise `hand_over`
  pauses input, restores the terminal, runs `tmux attach-session` with `TMUX`
  unset, then re-enters the terminal (which erases it), resets both of ratatui's
  buffers so the next frame is drawn whole, and resumes input, whether tmux
  attached or failed. Never `Terminal::clear` there: it asks the terminal where
  its cursor is, and on a terminal that does not answer it gave up after two
  seconds and left a partial frame over tmux's screen. The attach PTY test
  answers no queries, so it would catch that coming back. The input thread blocks in `event::read`,
  so idle it wakes for nothing; a blocked read cannot be called off, so
  `InputGate::pause` raises SIGWINCH on the process (crossterm's Unix source
  polls for it beside the terminal, so the read returns with a resize) and
  returns only once the reader has parked on a condition variable. The workspace's own session is
  refused. tmux options are untouched by attaching, so nothing needs restoring
  on the way back.
- **Workspaces are sessions, and one authority moves between them.**
  `Session::ensure` tags each session it sets up with the
  `@ttree_tile_workspace` user option (left on at exit, so it stays listed),
  and `workspaces::list` reads the tag in one `list-sessions`, sorted by name,
  which is also the order `1`-`9` count in. `W` is the sidebar's workspaces
  view (`Enter` switches, `n` names a new one); `1`-`9` also work after the
  prefix. Like attaching, the view only records a `SwitchTo` in `UiState`, and
  the loop does it, since the switch moves the coordination socket.
  `Engine::switch_to` saves the layout, waits for a reply over the old
  control connection (a `resize-window` still queued would pin the session
  again as it lands), hands the session back exactly as `shutdown` does, then
  ensures the target and attaches while the old connection still streams. The
  new connection must answer `list-windows` before it counts, because tmux
  acknowledges an attach even when something ends the session straight after
  (the live test uses a `client-attached` hook that kills it). On failure the
  target is handed back and the old session `reclaim`ed with its original
  values, its rects reset so sizes are pushed again. On success the old
  connection is dropped, its panes' screens removed, and the target loaded by
  the same `load_workspace` that `start` uses. Notifications carry a connection
  number (`Notifications::issue` / `make_current`), so the old connection's
  `%exit` is never taken for the new one's. The panic hook reads
  `Engine::current_session`, which the engine keeps in step with `session`.
  In the app, `switch_workspace` stops the acceptor (the listener stays bound,
  so a follower connecting then waits in the backlog instead of becoming a
  second authority), refuses if followers are connected or the target is the
  session ttree-tile runs in, claims the target's socket with
  `ipc::claim_or_connect` (a live socket means "<name> is open in another
  terminal"), and only after `switch_to` succeeds removes the old socket file
  and accepts on the new one; any failure resumes accepting on the old one.
  `run` removes whichever socket is current at exit, never the one it started
  with, which by then may be another instance's. A follower cannot switch
  (the authority it follows would refuse) and says so. `m` is
  `Action::SendToWorkspace`: `resize-window -A` then `move-window -d` to the
  target's `$id` for each window, so pane ids, processes and keys survive; the
  leaves leave this tree without `close_node` (which kills windows), and the
  target adopts the windows as new ones when next shown. Sending to the current
  workspace does nothing, and sending every pane is refused because the session
  would end with its last window.
- **Line drawing is translated before the parser.** vt100 implements no
  character sets at all: `ESC ( 0` reaches its `unhandled_escape` and `SO`/`SI`
  are ignored outright, so an ncurses program, `dialog` or anything else
  drawing with DEC Special Graphics painted `lqqk` / `mqqj` / `x` as those
  letters, spilling over the frame around it. `ttree_core::charset` sits in
  front of every pane's bytes and turns
  the designated set's graphic bytes into the Unicode the parser can hold. It
  tracks the escape-sequence state to do it, because `m` and `q` are also CSI
  final bytes (`\e[0m` is a reset, not `\e[0└`) and an OSC title can hold any
  letter. Only an OSC ends on `BEL`, which is an xterm allowance; a DCS, APC,
  PM or SOS runs to `ST`, so a `BEL` in one of those is payload, and ending
  the string there dropped the scanner into Ground inside a payload it then
  rewrote. The designation is the program's, not the screen's, so it survives
  a reseed: `LeafTerm::reset` clears the held bytes and the open update but
  not the character set, since nothing re-announces it and an ncurses program
  that designated graphics once would otherwise draw letters for the rest of
  its life; it borrows the chunk unless a byte actually changed, so the common
  case costs one pass and no allocation. The designations are passed through
  rather than dropped, since vt100 ignores them and the OSC 52 and
  synchronized-update scanners downstream see exactly what tmux sent.
- **Whose event it is does not depend on whether it can be sent.**
  `program_owns_mouse` answers that on its own, from the pane and the mode it
  asked for, because `encode_mouse` returning `None` (a coordinate the
  original form cannot name, past column 223) means a report ttree-tile
  cannot send, not permission to start a selection in a pane whose program is
  tracking the mouse. Read off the send, a press past that column became a
  ttree-tile text selection while a press beside it went to the program, so
  one pane behaved as two.
- **A mouse report goes out in the form the program asked for.** The gate was
  only ever about the mouse *mode*, so every report was encoded as SGR; a
  program that enabled tracking without `?1006h` cannot read `\e[<0;20;10M`
  and types it out, which is the same leak `should_forward_mouse` exists to
  prevent. `encode_mouse` now takes the pane's `MouseProtocolEncoding` and
  writes the old `\e[M` form (or its UTF-8 variant) when that is what was
  asked for, and sends nothing when a coordinate is past what that form can
  name rather than sending a wrong one.
- **One cursor, the terminal's own.** tui-term's cursor overlay is turned off:
  it paints a reversed cell at every pane's cursor, and under the terminal's
  block cursor that cell inverts back, so the cursor being typed at vanishes.
  The real cursor is placed only for the focused pane in interactive mode.
- **A frame is one synchronized update.** `app::draw` writes `?2026h` and hides
  the cursor before ratatui's writes and closes the update after them, drawn
  or not. ratatui leaves the cursor showing while it writes the changed cells
  and places it last, so a terminal that painted in between showed it beside
  whatever cell changed last: it flickered from the prompt up to Claude Code's
  spinner.
- **Never the window it runs in.** Inside tmux on the same server (`$TMUX_PANE`
  believed only when the server's own `#{socket_path}` matches `$TMUX`, since
  pane ids repeat across servers), the sessions view and `Action::Import`
  refuse the window holding ttree-tile's own pane, with a short note:
  importing it would tile ttree-tile into itself. A follower checks its own
  window before asking,
  because the authority only knows its own pane.
- **A new screen is seeded from tmux, once.** `Engine::open_screen` is the one
  place a pane's vt100 screen is created (adopt, import, unpack, split,
  respawn, a pane change), and it reads what tmux shows through the existing
  control connection: `capture-pane -a` (the screen under an alternate one),
  `display-message` (size, cursor, alternate state, input modes), then
  `capture-pane -e -N`. A reconnect seeds every pane again. The screen is
  replaced on the reader task at the last reply (`command_then` +
  `OutputSink::reset`), because tmux queues pane output and replies in one
  ordered stream: output before the reply is in the capture and output after
  it is not, so replacing it there neither loses nor replays bytes. Without
  it an adopted pane stayed blank until its program wrote again.
- **Inside a reply, only its own `%end` counts.** Command output is verbatim,
  and a captured pane showing `%exit` or `%end ...` at a line start used to end
  the connection or cut the reply short; `parse_line_in` treats every other
  line as data. Commands containing a line break are refused, since control
  mode would run the rest of the line as a second command.
- **An image pastes over SSH through OSC 5522.** A terminal sends a paste
  down SSH as text and nothing else, so an image copied on the laptop could
  never reach a Claude Code running on the desktop. Ghostty 1.4 and kitty
  implement the kitty clipboard protocol's paste events: with `CSI ? 5522 h`
  every paste, text included, arrives as an offer (the MIME types on the
  clipboard and a one-time password) instead of a bracketed paste, and the
  program asks for one type with that password, which the terminal answers
  without a prompt (`paste.rs`). ttree turns the mode on in `enter_terminal`
  and off first thing in `restore_terminal`, so a shell or an attached tmux
  gets plain pastes back; a terminal that does not know the mode ignores it.
  Text, preferred whenever it is offered (a page or an editor offers an image
  of the copy as well), takes the bracketed-paste path. A PNG is saved to a
  `0600` file in a `0700` directory of the user's own
  (`paste::save_image`, under `$XDG_RUNTIME_DIR`, kept a day) and its path
  takes that same path, which Claude Code attaches as the image. It once
  went on this machine's clipboard (`wl-copy`) with Ctrl+V sent to the pane,
  which never worked where it mattered: a Claude Code started from an SSH
  session has no `WAYLAND_DISPLAY`, so it answers Ctrl+V with "no image over
  SSH" whatever the clipboard holds. crossterm cannot parse an OSC from
  the terminal: it reads `ESC ]` as Alt+`]` and each byte after it as a key,
  so `paste::Assembler` in the input thread reassembles `Alt+] 5522; ...`
  up to `Alt+\` (ST) or Ctrl+G (BEL), passes anything that stops matching
  through in order, and gives a held Alt+`]` back after 200 ms. **A piece can
  end on any byte**, and crossterm reports an `ESC` at the end of a read as
  the Escape key, so the assembler also takes Escape then `]` or `\`: over SSH
  an image's chunks were cut there every time, and those chunks were typed
  into the pane as base64 and missing from the file. An Escape is therefore
  held 25 ms. Once `5522;` has matched, what is held is dropped when it breaks
  and never typed, and a PNG without its `IEND` is refused. The packet
  rides the input channel as an `Event::Paste` behind `paste::MARK`, so
  nothing between the thread and the handler changed. The read request is
  queued in `UiState::to_terminal` and written by the loop after input,
  never from the input thread, where it could land inside a frame.
- **The terminal is polled, not waited on at an edge.** crossterm is built with
  `use-dev-tty` for the reader that comes with it. The default one sleeps on
  mio's edge-triggered epoll and reads 1024 bytes per wake-up, so what is left
  of a longer burst stays unread until something new arrives: a pasted image
  took seconds or never finished, and keys typed after it came out a slice of
  the backlog at a time, as if input had frozen.
- **A pane's images go to the terminal under ttree's own ids.** Claude Code's
  thumbnails are kitty graphics with Unicode placeholders: the data goes out
  in an escape and the picture is ordinary cells (U+10EEEE plus marks, the
  foreground color naming the image), so it moves, clips and hides with its
  pane for nothing. `graphics.rs` does the rest. `Scanner` sits in front of
  the pane's parser and takes the commands out, wrapped in tmux's passthrough
  or bare, cut anywhere. `Pool` gives each `(pane, id)` an id of ttree's own,
  since two panes may use the same one, and holds what the terminal is owed;
  `app::draw` writes it inside the frame, before the cells. `recolor` puts the
  id in the drawn cells, or blanks them when the image is unknown or the
  terminal draws none. Images placed at the cursor, files and shared memory
  are dropped, and data that is not base64 never reaches the terminal.
  `supported` goes by `TERM`, which survives SSH, and is false inside tmux.
  Only then does ttree set `CLAUDE_CODE_FORCE_TERMINAL_IMAGES` in the session
  (Claude Code asks tmux which terminal is outside, and a control client has
  none to name) and `allow-passthrough on` on its windows: with that off,
  Claude Code sends images bare, and tmux takes a bare `ESC _` string for the
  pane's title, which replaced the session's name with base64. Each instance
  has its own pool; a joining follower is sent the images with its repaint,
  and they are sent again after an attach hands the terminal back. After a
  restart they are gone until the program redraws (`Ctrl+L`).
- **Pastes follow the pane's own mode.** A pane whose program enabled
  bracketed paste (`?2004h`, read from its vt100 screen) gets the text inside
  `\e[200~` ... `\e[201~`, with any markers already in the text removed so a
  paste cannot close the bracket and inject keys; nvim autoindented every
  pasted line without them. Other panes get `\r\n` and `\r` as `\n`, because
  Claude Code submits on `\r`.
- **Input goes to tmux in small commands.** `send-keys -H` takes each byte as
  an argument, and tmux's parser refuses a command somewhere between 5000 and
  10000 of them, so a long paste in one command vanished without a word.
  `send_keys_cmds` sends 256 bytes at a time; commands on one connection run
  in order, so a piece can end anywhere.
- **Synchronized updates are honored.** vt100 ignores `?2026h`/`?2026l`, and
  tmux passes them through `%output` untouched, so `terms.rs` holds a pane's
  bytes between the markers and parses them together (drawn anyway after
  `SYNC_TIMEOUT`). Without it, frames caught mid-redraw show half-erased rows
  and the cursor at the write position. Bytes are held, not screen copies,
  because a busy program opens an update every frame.
