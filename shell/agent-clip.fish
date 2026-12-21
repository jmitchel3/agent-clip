# Fish integration for agent-clip.
# Source from ~/.config/fish/config.fish:  source /path/to/agent-clip/shell/agent-clip.fish

function ac --description "Load a queued agent-clip command onto the prompt"
    set -l payload
    if test (count $argv) -gt 0; and test "$argv[1]" = "-i" -o "$argv[1]" = "--pick"
        set -e argv[1]
        set payload (agent-clip pick $argv | string collect)
        set -f result $pipestatus[1]
    else
        set payload (agent-clip pull $argv | string collect)
        set -f result $pipestatus[1]
    end
    test "$result" -eq 0; or return $result
    commandline -r -- "$payload"; or return $status
    commandline -f repaint
end

if status is-interactive
    bind \cx\ca 'ac; or commandline -f repaint'
end
