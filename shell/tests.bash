#!/usr/bin/env bash
# Exercise both the Readline path and plain ac's history fallback.
set -eu
set -o history
HISTFILE=/dev/null
# shellcheck source=agent-clip.bash
source "$(dirname "$0")/agent-clip.bash"
agent-clip() {
  [[ "$1" == "pull" || "$1" == "pick" ]] || return 2
  [[ "$2" != "missing" ]] || return 9
  # Intentionally keep the example variable literal.
  # shellcheck disable=SC2016
  printf '%s\n' 'echo "$HOME"' '' 'echo second'
}
expected=$'echo "$HOME"\n\necho second'
ac 1
[[ "$(fc -ln -1)" == *'echo second'* ]]
READLINE_LINE=""
ac -i 1
[[ "$READLINE_LINE" == "$expected" && "$READLINE_POINT" -eq "${#expected}" ]]
result=0
ac missing || result=$?
[[ "$result" -eq 9 && "$READLINE_LINE" == "$expected" ]]
echo 'Bash adapter checks passed'
