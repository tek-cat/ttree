#!/usr/bin/env bash
# Capture the README hero screenshot -> docs/screenshot.png, and copy
# it to public/screenshot.png for the landing page's link preview.
#
# The shot: one tiled workspace. An editor on the left; on the right a tabbed
# group (an agent's log and a test run) above a shell with the git log, and the
# sidebar showing the container tree. That is splits, a tab group and nesting in
# a single frame.
#
# Everything runs against a THROWAWAY tmux server so your real sessions are
# never touched:
#   1. TMUX/TMUX_PANE are unset, and every tmux call and ttree itself use a
#      private socket name (-L) inside a throwaway TMUX_TMPDIR.
#   2. tmux starts with a demo config (-f), never your own ~/.tmux.conf.
#   3. a throwaway XDG_CONFIG_HOME, so ~/.config/ttree is never touched.
#   4. the cleanup trap kills only that private server.
# Pane contents are this repository's own source, its git log and its tests,
# plus a scripted agent log, so nothing from the machine it runs on shows up.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/.." && pwd)"

unset TMUX TMUX_PANE
export TMUX_TMPDIR="$(mktemp -d -t ttree-hero-XXXXXX)"
export XDG_CONFIG_HOME="$TMUX_TMPDIR/xdg"
mkdir -p "$TMUX_TMPDIR/bin" "$XDG_CONFIG_HOME/ttree"
export PATH="$TMUX_TMPDIR/bin:$REPO/target/release:$PATH"
SOCK="ttree-hero"
t() { tmux -L "$SOCK" -f "$TMUX_TMPDIR/tmux.conf" "$@"; }

cleanup() {
  tmux -L "$SOCK" kill-server 2>/dev/null || true
  rm -rf "$TMUX_TMPDIR"
}
trap cleanup EXIT

# Status colors are what ttree's own chrome takes on; these match the VHS theme.
cat > "$TMUX_TMPDIR/tmux.conf" <<'CONF'
set -g default-terminal "tmux-256color"
set -g default-shell /bin/bash
set -g status-style "bg=#26233a,fg=#e0def4"
set -g window-status-current-style "bg=#c4a7e7,fg=#191724"
set -g status-left-style "fg=#9ccfd8"
set -g status-right-style "fg=#f6c177"
CONF

# A prompt that names nothing about the machine.
cat > "$TMUX_TMPDIR/bashrc" <<'RC'
PS1='\[\e[38;5;183m\]~/ttree\[\e[0m\] \[\e[38;5;245m\]main\[\e[0m\]\n\[\e[38;5;183m\]❯\[\e[0m\] '
RC
SH="bash --rcfile $TMUX_TMPDIR/bashrc -i"

# The agent pane's log, scripted.
cat > "$TMUX_TMPDIR/bin/agent-log" <<'LOG'
#!/usr/bin/env bash
c() { printf '\e[%sm%s\e[0m' "$1" "$2"; }
lines=(
  "$(c '38;5;183' 'task') make split weights survive a restart"
  ""
  "$(c '38;5;245' 'read ')  ttree-tile/src/tree.rs"
  "$(c '38;5;245' 'read ')  ttree-tile/src/persist.rs"
  "$(c '38;5;222' 'edit ')  ttree-tile/src/persist.rs  $(c '38;5;114' '+18') $(c '38;5;204' '-4')"
  "$(c '38;5;222' 'edit ')  ttree-tile/src/tree.rs     $(c '38;5;114' '+6')  $(c '38;5;204' '-1')"
  "$(c '38;5;117' 'run  ')  cargo test -p ttree-tile persist"
  "       test result: $(c '38;5;114' 'ok'). 12 passed; 0 failed"
  ""
  "$(c '38;5;114' 'done') weights are saved per container and"
  "     read back before the first layout pass."
  ""
  "$(c '38;5;245' 'waiting for review…')"
)
draw() { clear; for l in "${lines[@]}"; do printf '%s\n' "$l"; done; }
# Drawn again whenever the pane is resized, as a real program would.
trap draw WINCH
draw
while :; do sleep 0.2; done
LOG
chmod +x "$TMUX_TMPDIR/bin/agent-log"

echo "==> Building ttree (release)..."
( cd "$REPO" && cargo build --release -q )
( cd "$REPO" && cargo test -q -p ttree-core --no-run 2>/dev/null ) || true

echo "==> Laying out the demo session on a private tmux server..."
# Built with plain tmux splits, then `ttree --unpack` turns them into tiles:
#   { editor | [ {agent | tests} / git ] }
t new-session -d -s work -x 200 -y 60 -n editor "$SH"
EDITOR_P="$(t display-message -t work -p '#{pane_id}')"
RIGHT_P="$(t split-window -h -t "$EDITOR_P" -l 55% -P -F '#{pane_id}' "$SH")"
GIT_P="$(t split-window -v -t "$RIGHT_P" -l 40% -P -F '#{pane_id}' "$SH")"
TESTS_P="$(t split-window -h -t "$RIGHT_P" -P -F '#{pane_id}' "$SH")"
AGENT_P="$RIGHT_P"
sleep 0.5

t send-keys -t "$EDITOR_P" "cd '$REPO' && clear && nvim --clean -c 'set number nowrap noshowmode' -c 'hi Normal ctermbg=NONE guibg=NONE' +35 -c 'normal zt' ttree-tile/src/tree.rs" Enter
t send-keys -t "$AGENT_P" "clear && agent-log" Enter
t send-keys -t "$TESTS_P" "cd '$REPO' && clear && cargo test -p ttree-core --lib 2>&1 | grep -E '^test ' | tail -n 30" Enter
t send-keys -t "$GIT_P" "cd '$REPO' && clear && git log --graph --oneline --decorate=no --color=always -n 14 | cat" Enter
sleep 6

# ttree runs inside a "stage" session on the same private server, sized to the
# picture; its screen is read back with capture-pane and rendered to PNG by
# headless Chromium (see ansi2html.py). No terminal window or recorder needed.
COLS=150 ROWS=42
t new-session -d -s stage -x "$COLS" -y "$ROWS" "$SH"
sleep 0.5
t send-keys -t stage "clear && ttree -L $SOCK --session work --unpack --no-animations" Enter
sleep 4

# Once ttree has unpacked the panes into windows of their own, give the tabs
# names worth reading. A pane id resolves to whichever window holds it.
t rename-window -t "$EDITOR_P" editor
t rename-window -t "$AGENT_P" agent
t rename-window -t "$TESTS_P" tests
t rename-window -t "$GIT_P" git
sleep 1

# Keys the shot needs (focus, grouping), sent as if typed into ttree.
# l: focus the agent pane; w: make its container (agent | tests) tabbed.
for k in ${HERO_KEYS:-l w}; do t send-keys -t stage "$k"; sleep 0.6; done
sleep 1.5

echo "==> Rendering screenshot..."
t capture-pane -e -p -t stage > "$TMUX_TMPDIR/screen.ans"
python3 -I "$SCRIPT_DIR/ansi2html.py" "$TMUX_TMPDIR/screen.ans" "$TMUX_TMPDIR/screen.html" \
  --cols "$COLS" --rows "$ROWS" --size 16
# Hack at 16px is about 9.63px a cell (rounded up so nothing clips) and 19.2px a line.
W=$(python3 -I -c "import math; print(math.ceil($COLS*9.7))")
H=$(python3 -I -c "import math; print(math.ceil($ROWS*19.2))")
chromium --headless --disable-gpu --hide-scrollbars --force-device-scale-factor=2 \
  --window-size="$W,$H" --screenshot="$REPO/docs/screenshot.png" \
  "file://$TMUX_TMPDIR/screen.html" >/dev/null 2>&1
cp "$REPO/docs/screenshot.png" "$REPO/public/screenshot.png"
t send-keys -t stage q; sleep 0.3; t send-keys -t stage y

echo "Done -> docs/screenshot.png, public/screenshot.png"
