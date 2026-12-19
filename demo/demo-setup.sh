#!/usr/bin/env bash
# Runs inside the VHS image (record-demo.sh starts it): installs tmux, lays
# out the demo's sessions, records demo.tape, then burns in the captions.
# /src is the repo (read-only), /work holds ttree, the tape and the output.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive LANG=C.UTF-8 TERM=xterm-256color
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends tmux git neovim ca-certificates >/dev/null
install -m755 /work/ttree /usr/local/bin/ttree
install -m755 /src/demo/agent-log.sh /usr/local/bin/agent-log
git config --global --add safe.directory /src

cat > ~/.tmux.conf <<'CONF'
set -g default-terminal "tmux-256color"
set -g default-shell /bin/bash
set -g status-style "bg=#26233a,fg=#e0def4"
set -g window-status-current-style "bg=#c4a7e7,fg=#191724"
set -g status-left-style "fg=#9ccfd8"
set -g status-right-style "fg=#f6c177"
CONF
cat > ~/.bashrc <<'RC'
PS1='\[\e[38;5;183m\]~/ttree\[\e[0m\] \[\e[38;5;245m\]main\[\e[0m\] \[\e[38;5;183m\]❯\[\e[0m\] '
RC

# ttree's own session starts with the editor; agent, tests and git are
# running in another session, to be imported.
tmux new-session -d -s ttree-tile -x 150 -y 40 -n editor
tmux send-keys -t ttree-tile:editor "cd /src && clear && nvim --clean -c 'set number nowrap noshowmode' -c 'hi Normal ctermbg=NONE guibg=NONE' +44 -c 'normal zt' ttree-tile/src/tree.rs" Enter
tmux new-session -d -s running -x 150 -y 40 -n agent
tmux send-keys -t running:agent "clear && agent-log" Enter
tmux new-window -t running -n tests
tmux send-keys -t running:tests "clear && cat /src/demo/tests.txt" Enter
tmux new-window -t running -n git
tmux send-keys -t running:git "cd /src && clear" Enter
sleep 2

cd /work
vhs demo.tape
# Stretch the recording to the length the captions were timed against
# (make-demo.py's length.txt), so each caption starts with its first key.
raw=$(ffprobe -v error -show_entries format=duration -of csv=p=0 demo-raw.mp4)
stretch=$(awk -v want="$(cat length.txt)" -v got="$raw" 'BEGIN { printf "%.5f", want / got }')
echo "recorded ${raw}s, captions timed for $(cat length.txt)s: stretching by $stretch"
sed -i "1s/^/setpts=PTS*$stretch,/" captions.ffscript
ffmpeg -hide_banner -loglevel error -y -i demo-raw.mp4 -filter_script:v captions.ffscript \
  -c:v libx264 -pix_fmt yuv420p -crf 24 -preset slow -movflags +faststart -an demo.mp4
ffmpeg -hide_banner -loglevel error -y -i demo.mp4 \
  -c:v libvpx-vp9 -b:v 0 -crf 36 -row-mt 1 -an demo.webm
# The poster is the video's own size, at the moment make-demo.py names (the
# git log typed into the stack beside the editor), with the caption band
# blanked: a caption there would read as the first step's.
band=$(cat band.txt)
ffmpeg -hide_banner -loglevel error -y -ss "$(cat poster.txt)" -i demo.mp4 -frames:v 1 \
  -vf "drawbox=x=0:y=ih-$band:w=iw:h=$band:color=0x191724:t=fill" -c:v libwebp -quality 82 poster.webp
ls -la demo.mp4 demo.webm poster.webp
