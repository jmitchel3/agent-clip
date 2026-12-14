# Fish integration for agent-clip.
# Source from ~/.config/fish/config.fish:  source /path/to/agent-clip/shell/agent-clip.fish

function ac --description "Load a queued agent-clip command onto the prompt"
    set -l payload
    if test (count $argv) -gt 0; and test "$argv[1]" = "-i" -o "$argv[1]" = "--pick"
        set payload (agent-clip pick $argv[2..-1])
    else
        set payload (agent-clip pull $argv)
    end
    or return $status
    commandline -r -- (string join \n $payload)
    commandline -f repaint
end

if status is-interactive
    bind \cx\ca ac
end
