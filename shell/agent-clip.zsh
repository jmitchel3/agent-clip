# ac [id | -i | --group name | --cd]: load a command for this exact folder onto the prompt.
# Set AGENT_CLIP_TRACK_RESULTS=1 to record the exit status of an unchanged command
# (also set AGENT_CLIP_TRACK_EDITED=1 to record edited executions with --edited).
typeset -g _AGENT_CLIP_ARMED_ID='' _AGENT_CLIP_ARMED_REVISION='' _AGENT_CLIP_ARMED_CMD='' _AGENT_CLIP_ARMED_SKIP=0
typeset -g _AGENT_CLIP_RUNNING_ID='' _AGENT_CLIP_RUNNING_REVISION='' _AGENT_CLIP_RUNNING_EDITED=0

ac() {
  emulate -L zsh
  local clip_payload clip_token clip_id clip_revision clip_cmd
  _AGENT_CLIP_ARMED_ID=''
  _AGENT_CLIP_ARMED_CMD=''
  _AGENT_CLIP_ARMED_REVISION=''
  _AGENT_CLIP_ARMED_SKIP=0
  if [[ ${1-} == -i || ${1-} == --pick ]]; then
    shift
    clip_payload=$(agent-clip pick --with-token "$@") || return $?
  else
    clip_payload=$(agent-clip pull --with-token "$@") || return $?
  fi
  clip_token=${clip_payload%%$'\n'*}
  clip_id=${clip_token%%:*}
  clip_revision=${clip_token#*:}
  clip_cmd=${clip_payload#*$'\n'}
  if [[ $clip_id != (@|)<-> || $clip_revision != <-> || $clip_token != *:* || $clip_payload != *$'\n'* ]]; then
    print -u2 -- 'ac: expected a clip token and command; rebuild agent-clip with install.sh'
    return 1
  fi
  print -rz -- "$clip_cmd" || return $?
  if [[ ${AGENT_CLIP_TRACK_RESULTS:-0} == 1 ]]; then
    _AGENT_CLIP_ARMED_ID=$clip_id
    _AGENT_CLIP_ARMED_REVISION=$clip_revision
    _AGENT_CLIP_ARMED_CMD=$clip_cmd
    _AGENT_CLIP_ARMED_SKIP=1
  fi
}

# ZLE widget: inject newest queued command straight into $BUFFER without history noise.
_agent_clip_zle_pull() {
  emulate -L zsh
  local clip_payload clip_token clip_id clip_revision clip_cmd
  clip_payload=$(agent-clip pull --with-token 2>/dev/null) || { zle -M "agent-clip: nothing queued"; return 0; }
  clip_token=${clip_payload%%$'\n'*}
  clip_id=${clip_token%%:*}
  clip_revision=${clip_token#*:}
  clip_cmd=${clip_payload#*$'\n'}
  if [[ $clip_id == (@|)<-> && $clip_revision == <-> && $clip_token == *:* && $clip_payload == *$'\n'* ]]; then
    BUFFER=$clip_cmd
    CURSOR=${#BUFFER}
    if [[ ${AGENT_CLIP_TRACK_RESULTS:-0} == 1 ]]; then
      _AGENT_CLIP_ARMED_ID=$clip_id
      _AGENT_CLIP_ARMED_REVISION=$clip_revision
      _AGENT_CLIP_ARMED_CMD=$clip_cmd
      _AGENT_CLIP_ARMED_SKIP=0
    fi
    zle redisplay
  fi
}

_agent_clip_preexec() {
  emulate -L zsh
  _AGENT_CLIP_RUNNING_ID=''
  _AGENT_CLIP_RUNNING_REVISION=''
  _AGENT_CLIP_RUNNING_EDITED=0
  # $1 is the user's full typed text. Only an exact match counts unless AGENT_CLIP_TRACK_EDITED=1.
  if [[ ${AGENT_CLIP_TRACK_RESULTS:-0} == 1 && -n $_AGENT_CLIP_ARMED_ID ]]; then
    if [[ ${1-} == "$_AGENT_CLIP_ARMED_CMD" ]]; then
      _AGENT_CLIP_RUNNING_ID=$_AGENT_CLIP_ARMED_ID
      _AGENT_CLIP_RUNNING_REVISION=$_AGENT_CLIP_ARMED_REVISION
    elif [[ ${AGENT_CLIP_TRACK_EDITED:-0} == 1 ]]; then
      _AGENT_CLIP_RUNNING_ID=$_AGENT_CLIP_ARMED_ID
      _AGENT_CLIP_RUNNING_REVISION=$_AGENT_CLIP_ARMED_REVISION
      _AGENT_CLIP_RUNNING_EDITED=1
    fi
  fi
  _AGENT_CLIP_ARMED_ID=''
  _AGENT_CLIP_ARMED_REVISION=''
  _AGENT_CLIP_ARMED_CMD=''
  _AGENT_CLIP_ARMED_SKIP=0
  return 0
}

_agent_clip_precmd() {
  local clip_exit=$?
  emulate -L zsh
  local clip_id=$_AGENT_CLIP_RUNNING_ID
  local clip_revision=$_AGENT_CLIP_RUNNING_REVISION
  local clip_edited=$_AGENT_CLIP_RUNNING_EDITED
  _AGENT_CLIP_RUNNING_ID=''
  _AGENT_CLIP_RUNNING_REVISION=''
  _AGENT_CLIP_RUNNING_EDITED=0

  # If the user hit Ctrl+C or empty Enter on an armed prompt without running it, disarm.
  if [[ -n $_AGENT_CLIP_ARMED_ID ]]; then
    if (( _AGENT_CLIP_ARMED_SKIP > 0 )); then
      _AGENT_CLIP_ARMED_SKIP=0
    else
      _AGENT_CLIP_ARMED_ID=''
      _AGENT_CLIP_ARMED_REVISION=''
      _AGENT_CLIP_ARMED_CMD=''
    fi
  fi

  if [[ -n $clip_id && ${AGENT_CLIP_TRACK_RESULTS:-0} == 1 ]]; then
    local -a done_args=(done "@${clip_id#@}" --revision "$clip_revision" --exit-code "$clip_exit")
    (( clip_edited )) && done_args+=(--edited)
    if (( $+functions[agent-clip] )); then
      agent-clip "${done_args[@]}" >/dev/null
    else
      agent-clip "${done_args[@]}" >/dev/null 2>&1 &!
    fi
  fi
  # Zsh preserves the command's status across prompt hooks. Return success here
  # so a failed command does not suppress the user's remaining prompt hooks.
  return 0
}

autoload -Uz add-zsh-hook
add-zsh-hook -d preexec _agent_clip_preexec
add-zsh-hook -d precmd _agent_clip_precmd
add-zsh-hook preexec _agent_clip_preexec
add-zsh-hook precmd _agent_clip_precmd

if [[ -o interactive ]] && (( $+widgets )); then
  zle -N _agent_clip_zle_pull
  bindkey "${AGENT_CLIP_ZLE_KEY:-^X^A}" _agent_clip_zle_pull
fi
