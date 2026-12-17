#!/bin/zsh -f
# Isolated shell integration checks; never invokes the installed CLI or store.
setopt no_unset
clip_test_root=${0:A:h}
typeset -ga clip_test_records=()
typeset -g clip_test_fail=0 clip_test_cmd
clip_test_cmd=$(cat <<'EOF'
printf '%s\n' "$HOME" 'quoted text'
false
EOF
)

agent-clip() {
  case $1 in
    pull|pick)
      (( clip_test_fail )) && return 9
      print -r -- "12:3"$'\n'"$clip_test_cmd"
      ;;
    done)
      local tag="$2:$4:$6"
      [[ ${7-} == --edited ]] && tag+=":edited"
      clip_test_records+=("$tag")
      ;;
    *) return 2 ;;
  esac
}
clip_test_assert() {
  if ! eval "$1"; then
    print -u2 -- "FAIL: $2"
    exit 1
  fi
}
clip_test_exit() { return "$1"; }

clip_test_main() {
source "$clip_test_root/agent-clip.zsh"
AGENT_CLIP_TRACK_RESULTS=1
ac
read -rz clip_test_loaded
clip_test_assert '[[ $clip_test_loaded == "$clip_test_cmd" ]]' 'multiline quotes must reach the prompt unchanged'
_agent_clip_preexec "$clip_test_loaded"
clip_test_exit 7
_agent_clip_precmd
clip_test_assert '[[ ${clip_test_records[*]} == @12:3:7 ]]' 'failed command must record canonical id, revision, and exit code'
_agent_clip_precmd
clip_test_assert '(( ${#clip_test_records} == 1 ))' 'prompt redraw must not duplicate completion'

ac
read -rz clip_test_loaded
_agent_clip_preexec "$clip_test_loaded edited"
_agent_clip_precmd
clip_test_assert '(( ${#clip_test_records} == 1 ))' 'edited commands must not complete a clip'

AGENT_CLIP_TRACK_RESULTS=0
ac
read -rz clip_test_loaded
_agent_clip_preexec "$clip_test_loaded"
_agent_clip_precmd
clip_test_assert '(( ${#clip_test_records} == 1 ))' 'tracking must be opt-in'

AGENT_CLIP_TRACK_RESULTS=1
ac
read -rz clip_test_loaded
clip_test_fail=1
ac >/dev/null 2>&1
clip_test_result=$?
clip_test_assert '(( clip_test_result == 9 ))' 'pull failures must retain their status'
clip_test_assert '[[ -z $_AGENT_CLIP_ARMED_ID ]]' 'failed pulls must disarm previous clips'
clip_test_fail=0

source "$clip_test_root/agent-clip.zsh"
source "$clip_test_root/agent-clip.zsh"
clip_test_assert '(( ${#preexec_functions[(r)_agent_clip_preexec]} > 0 && ${#preexec_functions} == 1 ))' 're-sourcing must keep one preexec hook'
clip_test_assert '(( ${#precmd_functions[(r)_agent_clip_precmd]} > 0 && ${#precmd_functions} == 1 ))' 're-sourcing must keep one precmd hook'
ac
read -rz clip_test_loaded
_agent_clip_preexec "$clip_test_loaded"
true
_agent_clip_precmd
clip_test_assert '[[ ${clip_test_records[2]} == @12:3:0 ]]' 'successful command must record canonical id, revision, and exit zero'

# Opt-in edited tracking records --edited flag.
AGENT_CLIP_TRACK_EDITED=1
ac -i
read -rz clip_test_loaded
_agent_clip_preexec "$clip_test_loaded --verbose"
true
_agent_clip_precmd
clip_test_assert '[[ ${clip_test_records[3]} == @12:3:0:edited ]]' 'edited command with AGENT_CLIP_TRACK_EDITED=1 must record --edited'
AGENT_CLIP_TRACK_EDITED=0

# Ctrl+C (two precmds without preexec) disarms tracking.
ac
read -rz clip_test_loaded
_agent_clip_precmd
clip_test_assert '[[ $_AGENT_CLIP_ARMED_ID == 12 ]]' 'first precmd right after ac must stay armed'
_agent_clip_precmd
clip_test_assert '[[ -z $_AGENT_CLIP_ARMED_ID ]]' 'second precmd without preexec must disarm'

print -- 'shell tracking checks passed'
}
clip_test_main
