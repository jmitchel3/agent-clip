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
- **Works across machines.** Follow a remote machine, and commands its agents queue appear on this Mac.
- **Preserve shell syntax.** A quoted heredoc keeps quotes, `$vars`, spaces and internal line breaks intact. The CLI strips newline characters at both ends.
- **Review the whole command.** Expand a clip to read its complete script, note, directory, and originating agent before copying it.
- **Know what happened.** Track queued, copied, inserted, succeeded, and failed commands. Copying is a handoff; completion is recorded separately.
- **Keep the history.** Archive, restore, retry, or replace a clip without losing its history. `agent-clip stats` surfaces repeated requests and handoffs, plus recorded outcomes.

## Getting a command

| How | What happens |
| --- | --- |
| **Toast** | A card pops up top-right when an agent queues something and stays until you use it (drag it anywhere to move it out of the way). Click to copy (or open Preview first if flagged destructive): it briefly confirms in green with **✓ Done** / **✗ Failed** buttons and fades out cleanly without keeping focus, and brings the agent's terminal forward if jump-to-terminal is enabled. Use `< >` to step through a burst, **Preview** / **Copy + cd** / **Archive** inline, hover back on to hold, or hit ✕ to dismiss one (`⌥✕` dismisses all). |
| **Link in the agent's reply** | ⌘-click `agent-clip #12` to copy it, as if you had clicked its toast. Destructive commands open in Preview first. See [Links](#links). |
| **⌘⇧C** or click the menu bar icon | A persistent, movable, resizable window. Actively waited-on clips pin to the top with a live `⏳` badge; **⌘⇧C ↩** copies the top match. Stays open until you close it with the red macOS close button, `⌘W`, `esc`, or clicking the menu bar icon again. |
| **⌃⌥C** | Copies the newest ready command for the current project. No UI. |
| **`ac`** / **`^X^A`** in your terminal | Load the newest ready command for the current folder. Use `ac 12` for a specific clip, `ac -i` for the picker, or `ac --group setup` for the next step. In Bash, plain `ac` puts the command in history for Up-arrow recall. |
| **`agent-clip run`** | Interactively review, optionally edit (`e`), and execute a clip (or whole `--group`) inside a real PTY, automatically `cd`ing to its folder and recording exit status, duration, and opt-in scrubbed `--capture` output tail. |

Inside the picker (each row shows its clip id, the `#12` agents tell you about):

| Key | Action |
| --- | --- |
| `↩` / click | copy |
| `⇧↩` | copy with `cd` to the clip's directory |
| `⌘1` to `⌘9` | copy that row |
| `⌥↩` | archive (or restore when viewing archived clips) |
| `⌘D` / `⌘⇧F` / `⌘R` | mark done / failed / requeue |
| `⌘J` | jump to the agent's terminal (or open Herdr space if the terminal closed) |
| `⌘⇧O` | toggle clips older than the active window (default: last 7 days) |
| `⌘⇧A` | toggle archived clips |
| `space` / `⌘P` | open the full preview (`space` only when search is empty) |
| `⌘Z` | undo the last archive when search is empty or preview is open |
| `←` `→` / `tab` | switch project tab (arrows work while the search box is empty) |
| type | fuzzy multi-token search across commands, notes, groups, and projects; `34`, `#34`, `2612-34`, `2026-11#34`, or `@2055` jumps straight to matching clips in any project |
| `esc` | leave preview, then close |

The preview includes selectable command text, directory and worktree details, queued time, agent, note, status, and group. Its buttons mark a command **Done** or **Failed**, **Requeue** it, or archive it. Grouped commands show which earlier step is still unfinished. New clips preserve the selected clip while the picker is open.

`ac` and `agent-clip pull` default to the exact current directory, so a request for another worktree or a subfolder is not loaded accidentally. Use `--cwd DIR` to select another folder, an explicit clip ID to select that clip, or `-p project` to search the entire project. Use `--cd` to include a directory change when the target differs from the shell’s actual directory. For example, `ac --cwd ../other --cd` loads a command for a sibling folder. The directory changes when you run the text. A failed `cd` stops the whole script, including later lines, pipelines and compound commands.

| Shell | How the adapter works |
| --- | --- |
| zsh | Source `shell/agent-clip.zsh`. `ac` puts text on the next prompt. Control-X Control-A fills the current line. |
| Bash | Source `shell/agent-clip.bash`. Plain `ac` adds a history entry. Press Up to review it. Control-X Control-A fills the buffer when Bash exposes `READLINE_LINE` and falls back to history otherwise. |
| fish | Source `shell/agent-clip.fish` in `config.fish`. Control-X Control-A loads the command into the editor. Use scripts compatible with your shell. |

### Running a command

The app, terminal picker and `agent-clip run` display hidden control and direction characters as escapes during review. Copying or loading the command preserves its original text.

`agent-clip run` shows the command and working directory for confirmation. Enter runs it, `e` opens your editor and returns to review, `s` archives it, and `q` cancels. A missing target stops execution. Use `--no-cd` only when you intend to run in the current directory. `--yes` skips the confirmation prompt. In a group it covers only the outstanding revisions present when the run started.

The runner checks the reviewed revision, directory and group before starting and again before recording the result. If a command changes mid-run, the old process can finish but its result cannot complete the replacement. The app copies the text you clicked immediately and checks the displayed revision before recording the handoff. If the store changed, it reports the conflict and refreshes the view.

### Jump to the agent's terminal

`agent-clip add` records where the agent runs. Clicking a toast brings that session forward. For Herdr clips, copying from the picker, Preview, the menu, or `⌃⌥C` also switches to the originating terminal. This includes **Copy + cd**.

| Agent runs in | What the click does |
| --- | --- |
| Herdr app | Switches directly to the clip's space, tab, and pane (`space.select` / `tab.select` / `pane.focus`, or `agent.focus` for sub-agents) and brings Herdr forward. If the originating terminal window was closed, badges indicate it and jumping switches to the still-open Herdr space instead. If that space is closed too, it uses an open space in the same directory or project, or reports that both are closed. |
| herdr (terminal UI) | Focuses the space, tab and pane, then raises the terminal app showing herdr. |
| Terminal.app, iTerm2 | Selects the tab running the agent (matched by tty) and raises its window. |
| Ghostty | Ghostty doesn't expose ttys, so it focuses the terminal whose folder best matches the agent's. Two sessions in the same folder can pick the wrong one. |

Clips queued outside the Herdr app always go to their own terminal first. `⌘J` opens a Herdr space for the same project only when that terminal is gone.

When Codex runs commands through a background server, it can pass along only the thread ID. Agent Clip looks up the thread name in Codex’s local `session_index.jsonl` and matches it to one live Codex terminal in Herdr Core’s `terminals.json`. It saves the terminal ID without copying the title into the queue. Older clips with a thread ID can use the same lookup at jump time. If the name is missing or ambiguous, the copy still succeeds and the current terminal stays selected.

Turn off automatic switching with **Jump to terminal on toast clicks and Herdr copies** in the right-click menu. Use `⌘J` in the picker or `agent-clip focus ID` in a shell for a manual jump. macOS may ask for permission to control a terminal app on the first jump.

The active window only changes what the app lists. Older clips still count in Herdr's sidebar, keep their place in a group, and turn up when you search for their exact ID. An old step stays listed while a recent step in its group is waiting for it. If an agent queues an old clip again, it returns to the list.

Right-click the menu bar icon for settings: project filter, active recency window (default: last 7 days), toast on/off, bulk archive, open the log.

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

## Links

`agent-clip add` prints a Markdown link for the agent to put in its reply:

```
agent-clip #12 [my-app] gh auth login
Link for your reply: [agent-clip #12](agent-clip://copy/3f9a2c417be0d5e8)
```

Opening it copies the clip and confirms with a toast. `open agent-clip://copy/…` does the same from a script.

- **It works across machines.** A link printed on a machine you follow copies that clip on this Mac.
- **It follows the clip.** After `replace`, the same link copies the new command. An archived clip has to be restored first.
- **It can't be guessed.** A link holds a random key, never a clip number or command text, so a web page can't use one to change your clipboard.
- **The agent and terminal must support links.** The agent has to render Markdown links as terminal hyperlinks (OSC 8), as Claude Code does, and the terminal has to open them.
- **Older clips have no link.** One queued before this feature gets a link when an agent queues the same command again.

## Clips from other machines

Install the same release of Agent Clip on both machines. Then, on the Mac you sit at, follow the other one:

```bash
agent-clip remote add cfe-mac-mini             # a machine Herdr knows (see: hc machine ls)
agent-clip remote add build --ssh me@build     # any host you can reach with an SSH key
```

The menu bar app keeps followed machines in sync. New commands show a toast, and your copies, results and archives go back to the machine that owns the clip. An agent there running `agent-clip wait` wakes up when you mark the command done here.

- **Labels name the machine.** `cfe-mac-mini#12` is the clip its agent calls `#12`. Use that form in the CLI and in picker search. A bare `12` always means a clip queued here.
- **Copying takes you there.** In the Herdr app, a copy switches to the agent's terminal on that machine, or to its space if the terminal closed. Paste the command there.
- **Remote commands stay out of local shells.** `ac`, `pull`, `run` and pane insertion refuse them. **Copy + cd** always includes the remote folder.
- **The owner decides conflicts.** If an agent replaces a command before your result arrives, the new command stays queued.
- **Lost connections recover.** Edits you make while a machine is unreachable are kept and sent later.

| Command | What it does |
| --- | --- |
| `agent-clip remote ls` | Shows each machine and any connection problem. |
| `agent-clip remote rm NAME` | Stops following. Clips stay queued on that machine and become archived history here. |
| `agent-clip remote sync` | Syncs once, without the app. |
| `agent-clip remote watch` | Keeps syncing without the app. |

A machine added by name uses the connection Herdr already holds, so password logins work. With `--ssh`, key authentication must work without a prompt. If `agent-clip` isn't on the remote PATH or in `~/.local/bin`, pass its location with `--command`.

Followed clips are copied into this Mac's store, including their command text. The [retention rules](#expiry-and-retention) apply on both machines.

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

`wait` returns 0 for recorded success, 1 for failure, archive, unavailable text or a changed revision, and 124 for timeout. The default timeout is 30 seconds. It leaves the store unlocked while waiting. Copying a completed clip again preserves its outcome. Requeue starts a new revision, clears the current attempt details, and preserves the previous result in history.

For automation, keep the permanent ID and revision together. If `pull --json` reports `"id": 2055` and `"revision": 3`, use `agent-clip wait @2055 --revision 3` or `agent-clip done @2055 --revision 3`. The shell and picker use the same pair with `--with-token`.

### Expiry and retention

- `add --ttl 5m` sets a deadline. After it passes, CLI, MCP and app views hide the command, notes and captured output, including prior revisions. The clip stays in the log. You can no longer copy, insert, run, mark done or retry it.
- `add --ephemeral` redacts command text, notes and output on success or failure. Older command revisions are redacted when replaced. An ephemeral failure needs new text before retrying.
- An expired or redacted unfinished step keeps its group paused. `replace` supplies fresh text. It clears an elapsed deadline and retains a future deadline and the ephemeral setting. `archive` deliberately skips the step.
- Repeating a queued request with a shorter TTL or with `--ephemeral` tightens retention on the existing clip. A duplicate never extends a deadline.
- **Treat the local store as persistent history.** Expiry controls visibility and handoff. It does not erase stored bytes on a timer or recall text from a pasteboard, shell history, or backups. The menu bar app marks copies of sensitive and ephemeral commands as concealed and transient. Clipboard managers can ignore these hints.
- **Output capture is opt-in.** `run --capture` keeps up to 8 KiB of output after best-effort redaction. It omits lines longer than 32 KiB from the saved copy. Your terminal still receives the original output. Keep sensitive material out of commands and notes.

### Optional zsh result tracking

After sourcing `shell/agent-clip.zsh`, set `AGENT_CLIP_TRACK_RESULTS=1` in your shell or `.zshrc`. Then `ac` records the exit status when you execute the loaded command unchanged. It leaves command output in the terminal and never presses Enter for you.

By default an edit or a different command cancels tracking. Set `AGENT_CLIP_TRACK_EDITED=1` only if you want to attribute the next changed command to the loaded clip and mark the result as edited. Clips loaded through other interfaces also need a manual result. Each load carries a revision token, so a result from an older command cannot complete a clip that was replaced or requeued in the meantime.

### Restore or correct a clip

```bash
agent-clip archive 12
agent-clip restore 12                    # undo archive; keep the existing status
agent-clip retry 12                      # alias for requeue
agent-clip replace 12 -n "corrected command" <<'EOF'
npm test -- --runInBand
EOF
```

Replacement keeps the same clip ID and group and queues a new revision. Ordinary clips retain the previous command and note in history, subject to the retention rules above. Requeue also restores an archived clip. The picker offers undo for the last archive; `restore` can recover any archived clip by ID.

## Ordered groups

Queue a short sequence with the same `--group` name:

```bash
agent-clip add --group setup -n "install dependencies" -- npm install
agent-clip add --group setup -n "run tests" -- npm test
```

`ac --group setup` loads the earliest unfinished step. After marking it done, use the same command to load the next one. `agent-clip next --group setup` prints that step and marks it inserted, without executing it.

Groups are scoped to the project and exact working directory, and ordered by clip ID. Copying or inserting a step leaves later steps blocked until it succeeds. Archive an unwanted step to skip it; restore it to bring it back. Failed steps remain unfinished until you retry, complete, or archive them. The same group name in another worktree is a separate sequence.

## Install

Use macOS 14 or later. Install the CLI, app, Herdr plugin and shell adapters from the **same release**. Older clients may disagree about group readiness or monthly IDs.

The [v0.3.0 release](https://github.com/jmitchel3/agent-clip/releases/tag/v0.3.0) includes a universal ZIP for Apple Silicon and Intel, plus a SHA-256 checksum. The binaries are ad-hoc signed and have no Apple notarization. Keep the extracted directory for the optional plugin and shell adapters. Run its `install.sh` to install the prebuilt pair. If macOS blocks the download, build from source.

Building from source requires the Xcode command line tools and Rust. The release was tested with Rust 1.92.

```bash
git clone --branch v0.3.0 https://github.com/jmitchel3/agent-clip.git
cd agent-clip
./install.sh
echo "source $PWD/shell/agent-clip.zsh" >> ~/.zshrc   # optional: the `ac` command
```

`install.sh` checks the versions, installs `~/Applications/Agent Clip.app` and `~/.local/bin/agent-clip`, and registers a LaunchAgent so the app starts at login. Make sure `~/.local/bin` is on your PATH. `agent-clip --version` prints the CLI version. `agent-clip doctor` checks the app version and reports mismatches. Reload your shell adapter and restart any long-running MCP server after upgrading.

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
- Project is auto-detected from the git repo (override with `-p name`). Plain bash, no `!` prefix. In your reply, name the clip in one line, using the Markdown link that `add` prints (e.g. "queued [agent-clip #12](agent-clip://copy/3f9a2c417be0d5e8): gh auth login").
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
agent-clip run [12] [--group G] [--capture] [--no-cd] [--yes]
                                     # review & run in a real PTY; records exit code, timing, scrubbed output
agent-clip edit 12                    # edit a clip in $EDITOR and save as a new revision
agent-clip pick [-p project]          # terminal picker; prints the chosen command
agent-clip status 12 [--json]         # inspect current state
agent-clip wait 12 [--timeout 30] [--revision N]     # event-driven kqueue wait + live UI waiting badge
agent-clip done 12 [--exit-code 0] [--revision N] [-n NOTE]
                                     # record success or a nonzero failure code
agent-clip failed 12                 # record failure
agent-clip requeue 12                 # retry without erasing history
agent-clip replace 12 < command.sh    # replace from stdin, retaining the old revision
agent-clip archive [ids] [--copied]   # --copied excludes queued clips, including retries
agent-clip restore 12                 # undo archive
agent-clip projects                   # projects with clip counts
agent-clip mv-project old new         # retag clips after renaming a repo
agent-clip stats [-p project] [-d 7]  # repeated handoffs and recorded outcomes
agent-clip remote add NAME [--ssh DEST]  # follow clips queued on another machine
agent-clip mcp                        # run built-in stdio MCP server (JSON-RPC 2.0)
agent-clip doctor                     # check store, permissions, LaunchAgent, signing, and integrations
agent-clip completions zsh|bash|fish  # print shell completion script
```

### MCP Server (`agent-clip mcp`)

Configure your MCP client to start `agent-clip` with the argument `mcp` over stdio. The server uses the same store as the CLI.

| Tool | Behavior |
| --- | --- |
| `queue_command` | Returns the permanent integer `id`, monthly reference, `link`, revision and command assessment. |
| `get_command_status` | Reads the current status, history and any active waiter. |
| `list_pending` | Filters to queued, available commands before applying `limit`. Check `ready` for blocked group steps. Archived queued rows require `include_archived` and are never ready. |
| `wait_for_command` | Tracks one revision. Accepts an optional `revision` and `timeout_seconds`. Other requests can proceed during a wait, with up to 32 concurrent waits. Match replies by request ID. |
| `replace_command` | Keeps the permanent ID, advances the revision and optionally checks the expected `revision`. |

## Find your next alias

`agent-clip stats` counts queued records and handoffs. It excludes ephemeral, expired, redacted and flagged sensitive commands from the program and shape rankings.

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

The shared JSONL file lives at `~/.agent-clip/clips.jsonl`. Set `AGENT_CLIP_DIR` for a different store. The Rust CLI and Swift app serialize writers with the same `flock`. New commands append. Other writes use a synced temporary file and atomic rename. Rewrites retain unknown fields and nonempty malformed lines but trim surrounding whitespace and skip blank lines.

Each row has a permanent `id`. Monthly `display_id` numbers start at 1 in the local calendar month. Bare `12` or `#12` selects the newest active display match, then the newest archived display match, then the permanent ID as a fallback. Use `2611-12` or `2026-11#12` for a particular month, or `@2055` for the permanent ID. Quote references containing `#` in a shell. Legacy rows use their IDs and timestamp months as defaults. A missing state means `copied` when there are handoffs and `queued` otherwise. Missing revisions start at zero.

`cli/` reads Git metadata directly. `app/AgentClip.swift` uses AppKit and SwiftUI, Carbon hotkeys and raw Apple Events. File watches handle appends and replacements. Timers update expired commands and waiter badges. The terminal picker falls back to timed input checks on terminals that reject kqueue input registration.

See the [benchmark results](bench/BASELINE.md) and [measurement method](bench/README.md) for latency by store size, record format and operation.

## Development checks

```bash
cargo fmt --check --manifest-path cli/Cargo.toml
cargo clippy --locked --manifest-path cli/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path cli/Cargo.toml
python3 tests/test_terminal.py -v
python3 app/tests/test_model.py
python3 app/tests/test_interactions.py --functional-only
zsh -f shell/tests.zsh
/bin/bash --noprofile --norc shell/tests.bash
fish --no-config shell/tests.fish
```

The model and terminal tests use isolated stores. Both the CLI and Swift suite read [the same lifecycle fixtures](tests/lifecycle.json). The interaction driver requires a GUI login and uses its own named pasteboard. Omit `--functional-only` to enforce the strict 2 ms maximum. See [the macOS workflow](.github/workflows/macos.yml) for clean builds and installation tests.

### Building a distribution

`scripts/package-macos.sh dist` packages the current architecture. For a universal ZIP, install both Rust targets with `rustup target add aarch64-apple-darwin x86_64-apple-darwin` and use `scripts/package-macos.sh dist --universal`. The active Cargo and rustc must use that rustup toolchain. Store each build in a separate output directory.

`python3 tests/test_distribution.py dist -v` verifies the checksum, architectures, signatures, deployment targets and component versions, then tests installation and upgrade in a temporary home. The macOS workflow runs the native tests on Intel for pushes and pull requests. A manual run can select Apple Silicon. Both runners produce the same universal package format.

## Uninstall

```bash
launchctl bootout gui/$(id -u)/com.agent-clip
rm -rf ~/Applications/"Agent Clip.app" ~/Library/LaunchAgents/com.agent-clip.plist ~/.local/bin/agent-clip
herdr plugin uninstall agent-clip   # if you use herdr
rm -rf ~/.agent-clip   # your clip history
```
