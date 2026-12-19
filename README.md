# ttree

**Homepage:** [ttree.tek.cat](https://ttree.tek.cat/)

![ttree tiling four live tmux windows: an editor beside a tabbed group of an agent log and a test run, above a git log, with the container tree in the sidebar](docs/screenshot.png)

A terminal UI for tmux, written in Rust on [Ratatui](https://ratatui.rs). It tiles **live tmux windows** the way i3 tiles application windows: arbitrarily nested splits, tabs and stacks, all on one screen, with tmux still doing the actual terminal work. The panes are real tmux windows, so they outlive ttree and any plain tmux client can still attach to one.

Built for running many things at once: AI agent sessions, builds, tests and logs. Switching tmux windows by hand to check on each one is slow and easy to get wrong. ttree puts them on one screen at once, so a glance replaces a context switch. It is used mostly on a desktop or laptop, and the same workspace can be opened from another terminal, a phone running Termux included.

## Tiling live tmux windows

```bash
ttree                  # a workspace in the `ttree-tile` tmux session
ttree --session work   # a different workspace
ttree --import @4      # pull an existing window in, still running
ttree --fresh          # ignore the saved layout and start from one pane
```

- One tmux **control-mode** client streams every pane's output at once, which is
  what makes compositing many tmux windows onto one screen possible.
- Panes are real tmux windows, so they survive ttree exiting, and any plain
  tmux client can still attach to one. A pane closes when its process exits, and
  when the last one does, ttree exits too, the way tmux does.
- It starts in **normal mode**: plain keys arrange panes.
  `h`/`j`/`k`/`l` focus, `H`/`J`/`K`/`L` move, `%`/`"` split beside/below,
  `w`/`s` make a container tabbed or stacked, `e` flips the split, `r` is resize
  mode (`h`/`j`/`k`/`l` move the pane's border that way, as tmux's
  `resize-pane` does), `x` closes a pane (asking first), `:` runs one tmux command on this server
  (tmux's own prompt is drawn by tmux's client, which a control client never
  sees, so ttree asks for the command itself and puts what it printed in the
  bar; one that would end what is running, `kill-session`, `kill-server`,
  `kill-pane` and the like however tmux spells them, is asked about first, in a
  question naming what would go), `q` quits, `?` lists the rest. Repeated
  splits come out even; panes you have resized keep their proportions when
  another is added. `,` renames a pane (tmux's own binding):
  it renames the tmux window, so the name sticks and shows in plain tmux too,
  and an empty name goes back to automatic naming. With a container selected
  (`a` climbs to it, `d` goes back down), the same key names the container:
  `splitv (2)` becomes `agents (2)` in its tab, its stack title and the
  sidebar. That name is ttree's own, since a container has no tmux window
  behind it, and it is saved with the layout; an empty one brings the layout's
  own label back. Clicking the NORMAL /
  INTERACT label in the bar switches modes. `PageUp` / `PageDown` go straight
  to the focused pane, so a pager or editor can be paged without entering it.
- **Nested groups.** A group's rows and the frame around its panes are one
  continuous stroke: it opens at the first row, runs down past the rest of the
  list, along the bottom and back up the right to the body's own top edge, one
  column inside it. A group inside a group draws its header under the row that
  names it, hanging off a branch of that stroke, rather than below the whole
  list: a tabbed pair that is the second of three stacked panes has its strip
  on the row right after its own. Only the group being shown is opened out, so
  the header is always the chrome of what is on screen. Every header row
  carries the same marker, tabs included: pointing down is the one on screen,
  pointing right is one that is not, and the row on screen takes the heavy
  branch (`┝━`) and the bold too. Tabs are packed from the left at the width
  of their own names and joined by the line they hang on. Nothing is filled
  with color; the stroke takes the active color for its whole length when
  focus is anywhere inside the group, and everything else structural is faint.
  A pane with no group over it keeps its own square box.
- **Groups.** Moving the first or last tab of a tabbed group left or right (or
  the top or bottom pane of a stack up or down) takes it out to sit beside the
  group, and moving it back puts it in as the nearest tab again. A group left
  with one tab stays a group; moving that last pane in any direction dissolves
  the group where it stands.
- **Selecting a container.** `a` selects the container around the focused pane,
  and again for the one around that, up to the whole workspace; `d` comes back
  down. With a container selected, `H`/`J`/`K`/`L` move all of it, `w`/`s`/`e`
  retype it, `r` resizes it, the split keys put the new pane beside it, and `x`
  closes every pane in it after saying how many. `Enter` goes into its pane,
  and `h`/`j`/`k`/`l` or a click go back to focusing panes. Renaming and
  unpacking are for panes only.
- **`Enter` goes into the focused pane**, where every key reaches the program
  running there. Your tmux prefix is reserved: `prefix d` comes back out, `prefix <key>` runs a command, and
  `prefix prefix` sends one prefix through. A key the prefix has no command for
  reaches the pane as prefix then key, and every `Alt` chord goes to the pane,
  so shell word motions like `Alt+b` keep working. A paste into a program that
  enabled bracketed paste (nvim, most shells) arrives bracketed, so an editor
  does not autoindent it line by line.
- A **sidebar** on the left shows the workspace's container tree, and `Tab`
  swaps it for every session and window on the tmux server, where `Enter` pulls
  the selected window in with its process still running. The window ttree
  itself is running in is refused, since tiling it would draw ttree inside
  itself. The sessions view also manages sessions with ttree's keys: `n`
  creates one (detached), `r` renames the session or window under the cursor,
  `x` kills it after naming what will die, and `A` attaches the session in
  this terminal, coming back to the tiles when you detach (inside tmux on the
  same server it switches your client instead). Tiling's
  own session can be neither killed nor attached from there. `/` filters whichever view is showing as you type, keeping the
  containers or session above anything that matches; the selection follows
  the match, `Enter` acts on it as usual, and `Esc` clears the filter.
  `t` shows or hides it;
  `<` / `>` narrow and widen it from normal mode, or drag its edge. Nested
  stacks indent their title rows by nesting level.
- **Workspaces.** Every session ttree tiles is a workspace, and one
  ttree moves between them. `W` lists them in the sidebar, sorted by name
  and numbered, with the one on screen marked and each one's window count;
  `j`/`k` choose, `Enter` switches, `n` names a new one and switches to it, and
  `1` to `9` switch straight to that number from normal mode. Switching saves
  the layout and hands the session back the way quitting does (its options and
  window sizes restored), then tiles the other one with its own saved layout.
  `m` sends the focused pane, or every pane in a selected container, to another
  workspace by name or number: its windows move there still running, and show
  up as panes the next time that workspace is shown. A workspace open in
  another terminal is not taken from it, and a workspace another instance is
  following is not switched away from.
- Mouse: click to focus, click a tab or a sidebar row, scroll over the sidebar
  to move its selection (in the workspace view that moves pane focus), scroll
  over any header to scroll the focused pane, drag a border to resize,
  drag a pane by its frame (or with `Alt` held) to re-parent it, with a preview
  of where it will land. A plain drag inside a pane belongs to the program
  running there when it asked for the mouse; otherwise it selects text, as tmux
  does with `mouse on`, and letting go copies it to your clipboard as OSC 52
  (which works over SSH and through tmux). The selection stays highlighted
  until the next click or key, and copies from history when the pane is
  scrolled back.
- **Claude Code panes are named after their session.** `/rename` a session and
  its pane takes the name, in ttree and in plain tmux. A name you give a pane
  yourself with `,` stays; an empty one makes it automatic again.
- **Claude Code's image previews show in a pane.** In Ghostty or kitty, the
  thumbnails Claude Code draws in its fullscreen view (`/tui fullscreen`) are
  drawn in ttree too, in every pane at once, and over SSH. They work in
  sessions started in a pane ttree opened; after quitting and starting ttree
  again, `Ctrl+L` in a pane brings its previews back.
- **Paste images over SSH.** In Ghostty 1.4 or kitty, which implement the kitty
  clipboard protocol's paste events (OSC 5522), a paste (`Ctrl+Shift+V`)
  reaches ttree as an offer of what is on your terminal's clipboard. Text is
  pasted as before. An image is fetched, saved to a private file on the
  machine ttree runs on, and its path pasted into the pane, which Claude Code
  attaches as the image. Nothing to install on either end, and no clipboard
  or display needed on the remote one. Other terminals keep sending plain
  pastes, which work as they always have.
- **The wheel scrolls a pane's tmux history** when the program in it did not ask
  for the mouse (a shell, a build log), and still goes to the program when it
  did. A burst of notches (a touch scroll on a phone sends them faster than
  any of this can be drawn) is taken as one: one step of the history covering
  the whole flick, and one write to a program that wants the wheel itself,
  holding a report per notch. ttree reads the rows the pane shows at each step with `capture-pane`
  and draws them in place of the live screen, with `[history -N]` in the pane's
  title; output keeps arriving underneath. Scrolling back to the bottom,
  `Enter`, or a key sent to the pane returns to the live screen. A second
  instance following the workspace stays on the live screen: history is read
  through the one tmux connection the first instance holds.
- The arrangement and the sidebar's state (shown or hidden, width, view, which
  sessions are folded and where the sessions view's cursor was) are saved
  automatically to
  `~/.config/ttree/tile-layout-<session>.toml`, so quitting and starting again
  reattaches to every window still running, and anything someone else added
  to the session is picked up. Nothing is started by it: a pane whose window is
  gone is dropped. An adopted or imported pane shows what was already on its
  screen straight away, read from tmux, instead of waiting for its program to
  draw again.
- **Snapshots bring panes back after tmux itself exits** (a reboot, say), and
  only when you ask. `S` in normal mode asks for a name and saves a snapshot
  under it: the arrangement plus each pane's directory and foreground program.
  `R` lists your snapshots in the sidebar, newest first; `j`/`k` choose,
  `Enter` restores the one under the cursor (after asking), `x` deletes it, and
  `Esc` goes back. Restoring puts running windows back in their saved places
  and starts panes whose windows are gone again in their old directories.
  Snapshots live in `~/.config/ttree/snapshots/`, so one saved in any workspace
  can be restored into another. What a restored pane runs is up to rules you
  write in `~/.config/ttree/tile.toml`; without a matching rule it is a shell,
  so a saved `git push` or `rm` never runs again by itself:

  ```toml
  [[restore]]
  program = "claude"          # matched against the saved program's name
  run = "claude --continue"   # sh code; the pane drops to your shell after

  [[restore]]
  program = "nvim"
  run = "nvim {args}"         # {args}: the saved arguments, shell-quoted
  ```

  Every pane ttree starts has `TTREE_TILE_PANE` set to a stable id, so a
  rule can pass it to a script that finds exactly which session to resume. The
  rules file is ignored if other users can write to it, and snapshots are
  written readable by you only, since command lines can hold secrets.
- Start it a second time in another terminal and it follows the first, rendering
  the same tree at its own size rather than fighting over window sizes. It opens
  with the first one's sidebar (view, width, folds and cursor), and from then on
  its sidebar is its own.
- **Convert an existing session** with `ttree --session <name> --unpack`.
  Every window is adopted in place, and any window you split into tmux panes is
  unpacked: each pane moves into a window of its own with `break-pane`, keeping
  its process and scrollback, and tmux's split layout becomes the tile layout,
  proportions included. `u` does the same for the focused tile. When ttree
  exits, the session keeps running with its original option values and tmux
  re-fitting every window.

It runs on your normal tmux server (so `move-window` can import work that is
already running) but keeps to one dedicated session, which is the only session
whose options it sets (`window-size`, and `detach-on-destroy` so it can never be
moved onto one of your other sessions). On exit it puts both back and lets tmux
re-fit every window. `-L name` / `-S /path` point it at another server.

## Stack

- **Rust 2021** + Cargo
- [ratatui](https://ratatui.rs): TUI framework
- [tokio](https://tokio.rs): async runtime
- [crossterm](https://docs.rs/crossterm): terminal event handling
- [portable-pty](https://docs.rs/portable-pty): a terminal of its own for the end-to-end tests
- [vt100](https://docs.rs/vt100) + [tui-term](https://docs.rs/tui-term): a parsed screen per pane, and drawing it
- [slotmap](https://docs.rs/slotmap) + [tachyonfx](https://docs.rs/tachyonfx): the tiling manager's container arena and its transitions

## Install

```bash
cargo install --git https://gitlab.com/tek.cat/ttree
```

or from a checkout:

```bash
git clone https://gitlab.com/tek.cat/ttree.git
cd ttree
cargo install --path .
```

The binary lands in `~/.cargo/bin/ttree`, and it is the only one. Requires
Rust and tmux.

Prefer a prebuilt binary? Every tagged release publishes stripped binaries for **x86_64 Linux** (glibc, and a static musl build that runs on any distro), **aarch64 Linux**, and **aarch64 Android/Termux** on the [Releases page](https://gitlab.com/tek.cat/ttree/-/releases), built by CI.

**Debian and Ubuntu:** each release also carries `ttree_amd64.deb`, the static build packaged, which pulls in tmux:

```bash
curl -sSLO https://gitlab.com/tek.cat/ttree/-/releases/permalink/latest/downloads/ttree_amd64.deb
sudo apt install ./ttree_amd64.deb
```

**macOS:** Apple Silicon and Intel binaries are attached to the [GitHub releases](https://github.com/tek-cat/ttree/releases), built on GitHub's macOS runners. They are not signed, so macOS refuses the first run; clear the download flag once with `xattr -d com.apple.quarantine ttree`, or build with `cargo install` instead. On macOS, as on Linux, ttree keeps its files in `~/.config/ttree`.

## Run on Android / Termux

ttree also runs natively on Android under Termux (`aarch64`), which is handy for checking on a workspace from a phone. Building the full dependency tree on a phone tends to run out of RAM or disk, so the supported path is a cross-build on a laptop.

Two ways to get the binary onto the phone:

- **Prebuilt release binary (no toolchain needed).** Every tagged release attaches a stripped Android binary on the [Releases page](https://gitlab.com/tek.cat/ttree/-/releases). Pull the latest straight to the phone:

  ```sh
  curl -sSLo "$PREFIX/bin/ttree" \
    "https://gitlab.com/tek.cat/ttree/-/releases/permalink/latest/downloads/ttree-aarch64-linux-android"
  chmod +x "$PREFIX/bin/ttree"
  ```

- **Build it yourself.** No special dependency handling is needed: the tree builds for `aarch64-linux-android` as-is (no patches, no vendored crates). Cross-build on a laptop with `rustup` + Android NDK r28, then copy the binary over:

  ```sh
  scripts/build-android.sh                      # -> target/aarch64-linux-android/release/ttree
  ```

  Building natively inside Termux (`cargo build --release`) works too, but it is RAM- and disk-hungry on smaller phones, so the prebuilt binary above is usually the easier path.

In Termux, the install prefix is `$PREFIX/bin` (`/data/data/com.termux/files/usr/bin`). You also need `tmux` on the phone (`pkg install tmux`).

**Low-memory caveat:** ttree keeps a parsed vt100 screen for every pane it tiles, so on a memory-starved phone, tiling many busy panes can trip Android's low-memory killer (it can even take down `sshd`). Free RAM first, keep the pane count modest, and prefer `mosh` over plain SSH so the session survives a reconnect.

Full rationale, toolchain details, and the approaches that don't work (notably static musl): [`docs/android-termux-build.md`](docs/android-termux-build.md).

## Usage

Run `ttree` from any terminal, inside or outside tmux. There is one mode, so
every flag is a tiling flag: `ttree --help` lists them, and `?` inside lists
every key. The keys themselves are in the tiling section above.

### tmux options ttree changes

ttree keeps to the one session it tiles, and sets two options on it.
`window-size manual`, so each window's size is the compositor's to decide
rather than the smallest attached client's, and `detach-on-destroy on`, so a
client whose session ends is never moved onto one of your own sessions. Both
go back the way they were on exit, including from the panic hook, and every
window is handed back to tmux with `resize-window -A` first, since setting a
size is what made it manual in the first place.

Two user options carry ttree's own bookkeeping: `@ttree_tile_workspace` marks
a session as a workspace (left set on exit, so the workspace stays listed),
and `@ttree_tile_key` on each window is how a saved layout finds its pane
again after a tmux server restart renumbers the windows. Renaming a pane runs
`rename-window`, which turns that window's `automatic-rename` off; an empty
name turns it back on.

## Background

ttree began as a Rust rewrite of an earlier personal Python/[Textual](https://textual.textualize.io) prototype for the same workflow. This repository contains the Rust tool only.

Up to 0.2 it was a session browser: a tree of every session, window and pane with a live embedded preview beside it, which is what the name is about. Tiling started as a second mode and turned out to be the thing worth using, so 0.3 removed the browser. What it did with sessions is the tiling sidebar's sessions view, and the `browse-final` tag holds the last commit that had it.

## License

MIT. See [LICENSE](LICENSE).
