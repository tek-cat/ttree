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
