# 📋 agent-clip

**When agents need you to run a command, it goes here instead of into some long message that's impossible to copy.**

Claude Code, Codex, and Grok all hit the same wall: they need *you* to run something (a login, a `sudo`, an interactive prompt), so they print it in a wall of terminal text. Then you try to select it, the line wraps, a quote goes missing, and the command breaks.

agent-clip gives every agent session one shared queue. Agents drop commands in. You grab them from your menu bar when you're ready.

```
 Claude ─┐                                    ┌─ ⌘⇧C  picker
 Codex  ─┼─▶ agent-clip add ─▶ clips.jsonl ─▶─┼─ toast on new command
 Grok   ─┘                                    ├─ ⌃⌥C  copy newest
                                              └─ ac    load onto your zsh prompt
```

## What you get

- **One clipboard for every agent.** All sessions write to `~/.agent-clip/clips.jsonl`.
- **Sorted by project, with worktree context.** Worktrees share a project tab, while each command retains its exact directory, worktree root, and branch. Identical commands in different folders stay separate.
- **It knows where you are.** The picker opens on the project in your front terminal (Terminal.app, iTerm2, Ghostty, or Herdr).
- **Nothing gets mangled.** Agents pass commands through a quoted heredoc, so quotes, `$vars` and multi-line scripts arrive byte for byte.
- **Review the whole command.** Expand a clip to read its complete script, note, directory, and originating agent before copying it.
- **Know what happened.** Track queued, copied, inserted, succeeded, and failed commands. Copying is a handoff; completion is recorded separately.
- **Keep the history.** Archive, restore, retry, or replace a clip without losing its history. `agent-clip stats` surfaces repeated requests and handoffs, plus recorded outcomes.

## Getting a command

| How | What happens |
| --- | --- |
| **Toast** | A card pops up top-right when an agent queues something and stays until you use it (drag it anywhere to move it out of the way). Click to copy (or open Preview first if flagged destructive): it briefly confirms in green with **✓ Done** / **✗ Failed** buttons and fades out cleanly without keeping focus, and brings the agent's terminal forward if jump-to-terminal is enabled. Use `< >` to step through a burst, **Preview** / **Copy + cd** / **Archive** inline, hover back on to hold, or hit ✕ to dismiss one (`⌥✕` dismisses all). |
| **⌘⇧C** or click the menu bar icon | A persistent, movable, resizable window. Actively waited-on clips pin to the top with a live `⏳` badge; **⌘⇧C ↩** copies the top match. Stays open until you close it with the red macOS close button, `⌘W`, `esc`, or clicking the menu bar icon again. |
| **⌃⌥C** | Copies the newest ready command for the current project. No UI. |
| **`ac`** / **`^X^A`** in your terminal | Puts the newest ready command for this exact folder onto your prompt (zsh/bash/fish), ready to edit or run. `ac 12` loads #12; `ac -i` opens the TUI picker; `ac --group setup` loads the next unfinished step; `^X^A` inserts straight into your buffer without polluting history. |
| **`agent-clip run`** | Interactively review, optionally edit (`e`), and execute a clip (or whole `--group`) inside a real PTY, automatically `cd`ing to its folder and recording exit status, duration, and opt-in scrubbed `--capture` output tail. |

Inside the picker (each row shows its clip id, the `#12` agents tell you about):

| Key | Action |
| --- | --- |
| `↩` / click | copy |
| `⇧↩` | copy with `cd` to the clip's directory |
| `⌘1` to `⌘9` | copy that row |
| `⌥↩` | archive (or restore when viewing archived clips) |
| `⌘D` / `⌘⇧F` / `⌘R` | mark done / failed / requeue |
| `⌘J` | jump to the agent's terminal |
| `⌘⇧A` | toggle archived clips |
| `space` / `⌘P` | open the full preview (`space` only when search is empty) |
| `⌘Z` | undo the last archive when search is empty or preview is open |
| `←` `→` / `tab` | switch project tab (arrows work while the search box is empty) |
| type | fuzzy multi-token search across commands, notes, groups, and projects; `34`, `#34`, `2612-34`, `2026-11#34`, or `@2055` jumps straight to matching clips in any project |
| `esc` | leave preview, then close |

The preview includes selectable command text, directory and worktree details, queued time, agent, note, status, and group. Its buttons mark a command **Done** or **Failed**, **Requeue** it, or archive it. Grouped commands show which earlier step is still unfinished. New clips preserve the selected clip while the picker is open.

`ac` and `agent-clip pull` default to the exact current directory, so a request for another worktree or a subfolder is not loaded accidentally. Use `--cwd DIR` to select another folder, an explicit clip ID to select that clip, or `-p project` to search the entire project. Loading a command does not change your shell's directory.

### Jump to the agent's terminal

`agent-clip add` records where the agent runs, so clicking a toast also shows that session:

| Agent runs in | What the click does |
| --- | --- |
| Herdr app | Shows the agent's terminal (`herdr-app do agent.focus`) and brings Herdr forward. |
| herdr (terminal UI) | Focuses the space, tab and pane, then raises the terminal app showing herdr. |
| Terminal.app, iTerm2 | Selects the tab running the agent (matched by tty) and raises its window. |
| Ghostty | Ghostty doesn't expose ttys, so it focuses the terminal whose folder best matches the agent's. Two sessions in the same folder can pick the wrong one. |

The first jump into each app asks to let Agent Clip control it. Turn it off with "Toast click jumps to the agent's terminal" in the right-click menu. `agent-clip focus ID` does the herdr part from a shell.

Right-click the menu bar icon for settings: project filter, toast on/off, bulk archive, open the log.

### In herdr

If you use [herdr](https://herdr.dev), `install.sh` links a plugin that brings the picker into the terminal. It opens on the project of the focused pane, and ↩ types the command into that pane (without pressing Enter) instead of copying it. Multi-line commands arrive as a single paste, so nothing runs until you hit Enter.

Bind it in `~/.config/herdr/config.toml`:

```toml
[[keys.command]]
key = "prefix+y"
type = "plugin_action"
command = "agent-clip.pick"     # popup; closes after ↩

[[keys.command]]
key = "prefix+shift+y"
type = "plugin_action"
command = "agent-clip.panel"    # docked split that stays open
```

The docked panel types into the pane that was focused when you opened it, and updates live as agents queue commands. A failed insertion leaves the clip pending. Without the keybindings, run `herdr plugin action invoke agent-clip.pick`.

| Key | Terminal picker action |
| --- | --- |
| `↩` | insert into the target pane, or select when used standalone |
| `^y` | copy to the macOS clipboard |
| `^p` / `space` | open full preview (`space` only when search is empty) |
| `↑` / `↓` / `Page Up` / `Page Down` | navigate rows, or scroll the preview |
| `^d` / `^f` / `^r` | mark done / failed / requeue |
| `^o` | jump to the agent's terminal |
| `⌥↩` / `^x` | archive (or restore an archived clip) |
| `^a` | toggle archived clips |
| `^z` | restore the last archived clip |
| `tab` / `←` / `→` | switch project (arrows only when search is empty) |
| `esc` | leave preview; then close the popup or clear search in the panel |
| `^c` | close |

To show how many commands are waiting in each space, add the `$clips` token to the sidebar rows:

```toml
[ui.sidebar.spaces]
rows = [["state_icon", "workspace", "$clips"], ["branch", "git_status"]]
```

A space counts ready queued commands for every project open in its panes. Group steps waiting on an earlier step are excluded. The count refreshes when clips change (from the CLI, the picker or the menu bar app) and when panes, tabs or spaces open or change focus. `agent-clip herdr-sync` refreshes it by hand.

`agent-clip pick` also works on its own in any terminal: it prints the chosen command, so `cmd=$(agent-clip pick)` works.

## Completion and retries

New clips start as `queued`. A successful copy changes the state to `copied`; pulling or inserting changes it to `inserted`. Neither means the command ran. Mark the result in a picker, or use the CLI:

```bash
agent-clip done 12                       # succeeded
agent-clip failed 12                     # failed, exit code 1
agent-clip done 12 --exit-code 2          # failed, exit code 2
agent-clip status 12 --json              # inspect the clip and its history
agent-clip wait 12 --timeout 30          # let an agent wait for the result
agent-clip requeue 12                    # retry; retains copies and previous outcomes
```

`wait` exits 0 for success, 1 for failure or an archived clip, and 124 when its timeout expires. The default timeout is 30 seconds. It releases the store for other writers while waiting. Copying a completed clip again leaves its outcome intact; requeue it to start another attempt.

### Optional zsh result tracking

After sourcing `shell/agent-clip.zsh`, set `AGENT_CLIP_TRACK_RESULTS=1` in your shell or `.zshrc`. Then `ac` records the exit status when you execute the loaded command unchanged. It leaves command output in the terminal and never presses Enter for you.

If you edit the command or execute something else next, tracking is abandoned; mark the result yourself. Clips loaded through other interfaces also need a manual result. Each load carries a revision token, so a result from an older command cannot complete a clip that was replaced or requeued in the meantime.

### Restore or correct a clip

```bash
agent-clip archive 12
agent-clip restore 12                    # undo archive; keep the existing status
agent-clip retry 12                      # alias for requeue
agent-clip replace 12 -n "corrected command" <<'EOF'
npm test -- --runInBand
EOF
```

Replacement keeps the same clip ID and group, records the previous command and note in history, and queues a new revision. Requeue also restores an archived clip. The picker offers undo for the last archive; `restore` can recover any archived clip by ID.

## Ordered groups

Queue a short sequence with the same `--group` name:

```bash
agent-clip add --group setup -n "install dependencies" -- npm install
agent-clip add --group setup -n "run tests" -- npm test
```

`ac --group setup` loads the earliest unfinished step. After marking it done, use the same command to load the next one. `agent-clip next --group setup` prints that step and marks it inserted, without executing it.

Groups are scoped to the project and exact working directory, and ordered by clip ID. Copying or inserting a step leaves later steps blocked until it succeeds. Archive an unwanted step to skip it; restore it to bring it back. Failed steps remain unfinished until you retry, complete, or archive them. The same group name in another worktree is a separate sequence.

## Install

Requires macOS 14+, the Xcode command line tools (`xcode-select --install`) and Rust (`brew install rust`).

```bash
git clone https://github.com/jmitchel3/agent-clip.git
cd agent-clip
./install.sh
echo "source $PWD/shell/agent-clip.zsh" >> ~/.zshrc   # optional: the `ac` command
```

`install.sh` builds `~/Applications/Agent Clip.app`, builds and installs `agent-clip` into `~/.local/bin`, and registers a LaunchAgent so the app starts at login. Re-run it after pulling changes.

The first time the picker reads your Terminal tab, macOS asks to let Agent Clip control Terminal. Allow it, or project detection falls back to showing all projects.

## Teach your agents

Paste this into `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, and `~/.grok/AGENTS.md`:

````markdown
## Commands for the user to run
- When the user needs to run a shell command themselves (logins, sudo, interactive tools, anything you can't run), queue it on the agent clipboard instead of printing it for them to copy.
- Run from the project directory, one command per call, using a quoted heredoc so nothing gets mangled:
  ```
  agent-clip add -n "what it does" <<'EOF'
  gh auth login --scopes repo
  EOF
  ```
- Project is auto-detected from the git repo (override with `-p name`). Plain bash, no `!` prefix. In your reply, name the clip in one line (e.g. "queued #12: gh auth login").
- Queue from the exact directory where the command should run, or use `--cwd DIR`. Use a shared `--group NAME` for steps that must happen in order.
- A copied or inserted clip is not proof of completion. Check `agent-clip status ID --json` or use `agent-clip wait ID --timeout 30` when waiting for a recorded result.
- `agent-clip stats` shows commands repeated across sessions; suggest an alias or script when something keeps coming up.
````

**Codex users:** the workspace sandbox blocks writes outside the repo. Allow the clipboard store in `~/.codex/config.toml`:

```toml
[sandbox_workspace_write]
writable_roots = ["/Users/you/.agent-clip"]
```

## CLI

```bash
agent-clip add -n "note" [--ephemeral] [--ttl 5m] -- cmd args
                                     # or pass a script through stdin using a quoted heredoc
                                     # deduplication uses project, exact cwd, command and group
agent-clip ls [-p project] [-a] [--status S] [--group G] [--agent A] [-q Q]
                                     # list & filter (-a includes archived)
agent-clip show 12 [--meta]           # print the full command (or metadata + command)
agent-clip copy [12] [--cd]           # copy to the macOS clipboard (default: newest; --cd prepends cd)
agent-clip pull [12] [--cd]           # print and mark inserted; defaults to this exact folder
agent-clip pull --json                # command and identity for integrations
agent-clip next --group setup [--cd]  # print and mark inserted: earliest unfinished step
agent-clip run [12] [--group G] [--capture]
                                     # review & run in a real PTY; records exit code, timing, scrubbed output
agent-clip edit 12                    # edit a clip in $EDITOR and save as a new revision
agent-clip pick [-p project]          # terminal picker; prints the chosen command
agent-clip status 12 [--json]         # inspect current state
agent-clip wait 12 [--timeout 30]     # event-driven kqueue wait + live UI waiting badge
agent-clip done 12 [--exit-code 0] [-n NOTE]
                                     # record success or a nonzero failure code
agent-clip failed 12                 # record failure
agent-clip requeue 12                 # retry without erasing history
agent-clip replace 12 < command.sh    # replace from stdin, retaining the old revision
agent-clip archive [ids] [--copied]   # --copied excludes queued clips, including retries
agent-clip restore 12                 # undo archive
agent-clip projects                   # projects with clip counts
agent-clip mv-project old new         # retag clips after renaming a repo
agent-clip stats [-p project] [-d 7]  # repeated handoffs and recorded outcomes
agent-clip mcp                        # run built-in stdio MCP server (JSON-RPC 2.0)
agent-clip doctor                     # check store, permissions, LaunchAgent, signing, and integrations
agent-clip completions zsh|bash|fish  # print shell completion script
```

### MCP Server (`agent-clip mcp`)

Point any MCP-compatible client (Claude Desktop/Code, Codex, Cursor, Antigravity, Zed) at `agent-clip mcp` over stdio to expose structured tools (`queue_command`, `wait_for_command`, `replace_command`, `get_command_status`, `list_pending`) with zero shell escaping or sandbox write exceptions.

## Find your next alias

Every add and every copy is logged, so after a week you have real data on what agents keep asking you to run:

```
$ agent-clip stats
Top subcommands:
     6  docker compose
     3  gh auth

Repeated command shapes (alias / script candidates):
     6  docker compose exec web python manage.py <str>
        projects: my-app, my-api
```

"Shapes" group commands that differ only in quoted strings, numbers or hashes. Counts combine adds and copies; they do not imply successful executions. Recorded success and failure totals appear separately. If one shape keeps showing up, it's a script waiting to be written.

## How it works

- **Store:** `~/.agent-clip/clips.jsonl`, one JSON object per clip. Each clip keeps a permanent monotonic `id` plus a monthly `display_id` and `period` (`YYYY-MM`) that reset display numbers back to `#1` on the 1st of each month. Every clip also has a compact `YYMM-N` ref (e.g. `2612-55` for `#55` in Dec 2026), shown in `status`, `show --meta`, picker previews/tooltips, JSON outputs, and inline for older-month rows (e.g. `2611-55`). Bare numbers resolve to the newest matching display number; use `2611-55`, `2026-11#55`, or `@2055` to target an older clip unambiguously. The original fields (`id`, `ts`, `project`, `cwd`, `agent`, `note`, `cmd`, `copies`, `archived`) are joined by `display_id`, `period`, repository/worktree/branch context, optional `group`, `status`, `revision`, and `history`. Writers share an `flock`; `add` appends, other writes rewrite atomically, and lines that fail to parse are kept verbatim. Set `AGENT_CLIP_DIR` to move it.
- **Existing history:** clips without `display_id`/`period` fall back to their stored `id` and timestamp month; clips without `status` are read as `copied` if they have copies, otherwise `queued`. Missing revision defaults to zero. No migration or history reset is needed.
- **CLI:** `cli/`, a small Rust binary (about 3 ms per command). Project detection reads `.git` directly instead of spawning git.
- **App:** `app/AgentClip.swift`, a single-file AppKit + SwiftUI menu bar app. Hotkeys use Carbon `RegisterEventHotKey`, so no Accessibility permission is needed. Front-tab detection asks Terminal for the tab's tty with one raw Apple Event (no AppleScript interpreter loaded), then reads the shell's working directory with `libproc`. The app watches the store with kqueue rather than polling, and only reparses it when it changes.

## Development checks

```bash
cargo test --locked --manifest-path cli/Cargo.toml
python3 app/tests/test_model.py
zsh shell/tests.zsh
```

These checks use isolated stores. The Swift harness exercises the production model and storage code without launching the menu bar app or touching the clipboard.

## Uninstall

```bash
launchctl bootout gui/$(id -u)/com.agent-clip
rm -rf ~/Applications/"Agent Clip.app" ~/Library/LaunchAgents/com.agent-clip.plist ~/.local/bin/agent-clip
herdr plugin uninstall agent-clip   # if you use herdr
rm -rf ~/.agent-clip   # your clip history
```
