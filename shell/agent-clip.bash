# Bash integration for agent-clip.
# Source from ~/.bashrc:  source /path/to/agent-clip/shell/agent-clip.bash

ac() {
  local cmd
  if [[ "${1-}" == "-i" || "${1-}" == "--pick" ]]; then
    shift
    cmd="$(agent-clip pick "$@")" || return $?
  else
    cmd="$(agent-clip pull "$@")" || return $?
  fi
  if [[ -n "${READLINE_LINE+x}" ]]; then
    READLINE_LINE="$cmd"
    READLINE_POINT=${#READLINE_LINE}
  else
    # Add to readline history so Up-arrow immediately loads it without executing.
    history -s -- "$cmd"
    printf 'agent-clip: loaded into history (press ↑ to review/run)\n' >&2
  fi
}

if [[ $- == *i* ]]; then
  bind -x '"\C-x\C-a": ac'
fi
