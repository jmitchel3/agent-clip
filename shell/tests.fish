# Isolated fish adapter smoke test. No real prompt or store is needed.
source (dirname (status filename))/agent-clip.fish
function agent-clip
    test "$argv[2]" != missing; or return 9
    printf '%s\n' 'echo "$HOME"' '' 'echo second'
end
function commandline
    if test "$argv[1]" = -r
        test (count $argv) -eq 3; or exit 1
        set -g observed "$argv[3]"
    end
end
ac 1
set -l expected (printf '%s\n' 'echo "$HOME"' '' 'echo second' | string collect)
test "$observed" = "$expected"; or exit 1
set -g observed ''
ac -i 1
test "$observed" = "$expected"; or exit 1
ac missing
test "$status" -eq 9; or exit 1
echo 'Fish adapter checks passed'
