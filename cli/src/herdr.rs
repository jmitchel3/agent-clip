//! Herdr integration over its local socket (newline-delimited JSON requests).
//!
//! `sync` publishes each space's pending clip count as the `$clips` workspace metadata token,
//! which herdr can show in its sidebar. Writes trigger it asynchronously so CLI and TUI actions
//! never stall on socket I/O. Without a running herdr it is a no-op.

use super::{detect_project, paths, Store};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const SOURCE: &str = "agent-clip";
const SYNC_TIMEOUT: Duration = Duration::from_millis(250);
const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(2);

/// `$HERDR_SOCKET_PATH` inside herdr, else the default session's socket if one is listening.
pub fn socket() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("HERDR_SOCKET_PATH").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join("herdr/herdr.sock")).filter(|p| p.exists())
}

/// Reuses one Unix socket connection across multiple requests, transparently reconnecting once
/// if the server closes after a single reply.
struct Client {
    sock: PathBuf,
    timeout: Duration,
    stream: Option<UnixStream>,
}

impl Client {
    fn new(sock: &Path, timeout: Duration) -> Self {
        Self {
            sock: sock.to_path_buf(),
            timeout,
            stream: None,
        }
    }

    fn connect(&mut self) -> Result<&mut UnixStream, String> {
        if self.stream.is_none() {
            let s = UnixStream::connect(&self.sock).map_err(|e| format!("herdr socket: {e}"))?;
            let _ = s.set_read_timeout(Some(self.timeout));
            let _ = s.set_write_timeout(Some(self.timeout));
            self.stream = Some(s);
        }
        Ok(self.stream.as_mut().unwrap())
    }

    fn call_once(&mut self, method: &str, params: &Value) -> Result<Value, (String, bool)> {
        let s = self.connect().map_err(|e| (e, false))?;
        let req = json!({"id": "agent-clip", "method": method, "params": params});
        if let Err(e) = writeln!(s, "{req}") {
            self.stream = None;
            return Err((format!("herdr socket: {e}"), true));
        }
        let mut resp = String::new();
        let n = BufReader::new(&*s)
            .read_line(&mut resp)
            .map_err(|e| (format!("herdr socket: {e}"), true));
        match n {
            Ok(0) => {
                self.stream = None;
                Err(("herdr socket: closed".into(), true))
            }
            Err(e) => {
                self.stream = None;
                Err(e)
            }
            Ok(_) => {
                let mut v: Value =
                    serde_json::from_str(&resp).map_err(|_| (format!("herdr: bad reply {resp:?}"), false))?;
                match v.get("error").filter(|error| !error.is_null()) {
                    Some(e) => Err((
                        format!(
                            "herdr: {}",
                            e.get("message").and_then(Value::as_str).unwrap_or("request failed")
                        ),
                        false,
                    )),
                    None => Ok(v["result"].take()),
                }
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let reused = self.stream.is_some();
        match self.call_once(method, &params) {
            Ok(v) => Ok(v),
            Err((_, true)) if reused => self.call_once(method, &params).map_err(|(e, _)| e),
            Err((e, _)) => Err(e),
        }
    }
}

fn request(sock: &Path, method: &str, params: Value) -> Result<Value, String> {
    Client::new(sock, INTERACTIVE_TIMEOUT).request(method, params)
}

/// Types `text` into a pane without pressing Enter. `pane.send_input` bracket-pastes when the
/// pane's program asked for it, so multi-line commands land whole instead of running line 1.
pub fn send(pane: &str, text: &str) -> Result<(), String> {
    let sock = socket().ok_or("herdr is not running")?;
    request(
        &sock,
        "pane.send_input",
        json!({"pane_id": pane, "text": text, "keys": []}),
    )
    .map(|_| ())
}

/// Target pane and project folder from the context herdr hands plugin commands.
pub fn context() -> (Option<String>, Option<PathBuf>) {
    let ctx: Value = std::env::var("HERDR_PLUGIN_CONTEXT_JSON")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let str_of = |k: &str| {
        ctx.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let own = std::env::var("HERDR_PANE_ID").ok();
    let pane = str_of("focused_pane_id").filter(|p| Some(p) != own.as_ref());
    let cwd = str_of("focused_pane_cwd")
        .or_else(|| str_of("workspace_cwd"))
        .map(PathBuf::from);
    (pane, cwd)
}

/// Fire-and-forget sidebar refresh so CLI writes and TUI keypresses never block on socket I/O.
pub fn trigger_sync_async() {
    if !socket().is_some_and(|path| path.exists()) {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(mut child) = Command::new(exe)
            .arg("herdr-sync")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            // The MCP server and docked picker may outlive many syncs.
            let _ = std::thread::Builder::new().spawn(move || child.wait());
        }
    }
}

/// One writer refreshes the sidebar. Record pending work *before* attempting
/// the lock, and release it *before* checking again. A racing request is then
/// either covered by this writer's next pass or owns the next refresh itself.
fn coalesce(dir: &Path, mut refresh: impl FnMut() -> Result<(), String>) -> Result<(), String> {
    let io_error = |e| format!("herdr sync lock: {e}");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(io_error)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".herdr-sync.lock"))
        .map_err(io_error)?;
    // The dedicated lock's length is a single pending bit. No clip data
    // is written to it, and a crashed process never leaves a stale owner.
    lock.set_len(1).map_err(io_error)?;
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => return Ok(()),
                _ => return Err(io_error(err)),
            }
        }
        lock.set_len(0).map_err(io_error)?;
        let result = refresh();
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) } != 0 {
            return Err(io_error(std::io::Error::last_os_error()));
        }
        if lock.metadata().map_err(io_error)?.len() == 0 {
            return result;
        }
    }
}

pub fn sync() -> Result<(), String> {
    let Some(sock) = socket() else { return Ok(()) };
    let p = paths();
    coalesce(&p.dir, || sync_with_store(&sock, &Store::try_load_active(&p)?))
}

pub fn sync_with_store(sock: &Path, store: &Store) -> Result<(), String> {
    let mut client = Client::new(sock, SYNC_TIMEOUT);
    let panes = client.request("pane.list", json!({}))?;
    let mut spaces: BTreeMap<String, HashSet<String>> = BTreeMap::new();
    let mut cwd_projects: HashMap<&str, String> = HashMap::new();
    for pane in panes["panes"].as_array().into_iter().flatten() {
        let Some(ws) = pane["workspace_id"].as_str() else {
            continue;
        };
        let projects = spaces.entry(ws.to_string()).or_default();
        if let Some(cwd) = pane["cwd"].as_str().or(pane["foreground_cwd"].as_str()) {
            let project = cwd_projects
                .entry(cwd)
                .or_insert_with(|| detect_project(Path::new(cwd)))
                .clone();
            projects.insert(project);
        }
    }
    let blockers = super::GroupBlockers::new(store);
    let mut pending: HashMap<&str, usize> = HashMap::new();
    for (_, c) in store.clips().filter(|(_, c)| c.pending() && blockers.is_ready(c)) {
        *pending.entry(c.project()).or_default() += 1;
    }
    // Wall-clock millis keep seq increasing across the separate processes that report.
    let seq = (super::now() * 1000.0) as u64;
    for (ws, projects) in spaces {
        let n: usize = projects
            .iter()
            .map(|p| pending.get(p.as_str()).copied().unwrap_or(0))
            .sum();
        let value = (n > 0).then(|| format!("📋 {n}"));
        client.request(
            "workspace.report_metadata",
            json!({"workspace_id": ws, "source": SOURCE, "tokens": {"clips": value}, "seq": seq}),
        )?;
    }
    Ok(())
}

// When Codex runs tools in its detached app server, they inherit the thread ID
// but neither the TUI's HC_TERMINAL_ID nor its tty. The two local indexes are
// readable even when the tool sandbox can't connect to the Herdr socket.
#[derive(Deserialize)]
struct CodexThread {
    id: String,
    thread_name: String,
}

#[derive(Deserialize)]
struct CoreState {
    terminals: HashMap<String, CoreTerminal>,
}

#[derive(Deserialize)]
struct CoreTerminal {
    address: String,
    state: String,
    title: String,
    status: Option<CoreStatus>,
}

#[derive(Deserialize)]
struct CoreStatus {
    app: Option<String>,
}

fn codex_title_matches(title: &str, name: &str) -> bool {
    // Codex adds a spinner while working, or an animated "Action Required"
    // field while waiting for input. Never match the trailing folder name.
    let title = title
        .strip_prefix(|c: char| ('\u{2800}'..='\u{28ff}').contains(&c))
        .and_then(|s| s.strip_prefix(' '))
        .unwrap_or(title);
    let title = title
        .strip_prefix("Action Required | ")
        .or_else(|| {
            let (_, rest) = title.strip_prefix('[')?.split_once(']')?;
            rest.strip_prefix(" Action Required | ")
        })
        .unwrap_or(title);
    title == name || title.rsplit_once(" | ").is_some_and(|(thread, _)| thread == name)
}

pub fn codex_terminal(session: &str) -> Option<String> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"));
    let terminals = fs::read(state.join("herdr-core/default/terminals.json")).ok()?;
    let codex = std::env::var_os("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let index = fs::read_to_string(codex.join("session_index.jsonl")).ok()?;
    // Renames append a new entry for the same thread. Never guess from
    // the working directory, a partial title, or which terminal is active.
    let names: HashMap<_, _> = index
        .lines()
        .filter_map(|line| serde_json::from_str::<CodexThread>(line).ok())
        .map(|thread| (thread.id, thread.thread_name))
        .collect();
    let name = names.get(session)?.trim();
    if name.is_empty() || names.iter().any(|(id, other)| id != session && other.trim() == name) {
        return None;
    }
    let core: CoreState = serde_json::from_slice(&terminals).ok()?;
    let mut matches = core.terminals.into_values().filter(|t| {
        t.state == "live"
            && t.status.as_ref().and_then(|s| s.app.as_deref()) == Some("codex")
            && codex_title_matches(&t.title, name)
    });
    let address = matches.next()?.address;
    (!address.is_empty() && matches.next().is_none()).then_some(address)
}

/// Shows the session a clip was queued from in Herdr (Herdr app terminal or herdr pane).
pub fn focus(clip: &Value) -> Result<&'static str, String> {
    if let Some(term) = clip["hc_terminal"].as_str() {
        return focus_app(term).map(|_| "herdr-app");
    }
    let Some(pane) = clip["herdr_pane"].as_str() else {
        // Also recover older clips, or ones queued before the title appeared.
        if clip["agent"] == "codex" && !clip["tty"].is_string() {
            if let Some(term) = clip["session_id"].as_str().and_then(codex_terminal) {
                return focus_app(&term).map(|_| "herdr-app");
            }
        }
        return Err("clip was not queued from herdr or its terminal could not be identified".into());
    };
    let sock = clip["herdr_socket"]
        .as_str()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(socket)
        .ok_or("herdr is not running")?;
    let mut client = Client::new(&sock, INTERACTIVE_TIMEOUT);
    let info = client.request("pane.get", json!({"pane_id": pane}))?;
    let info = info.get("pane").unwrap_or(&info);
    if let Some(ws) = info["workspace_id"].as_str() {
        client.request("workspace.focus", json!({"workspace_id": ws}))?;
    }
    if let Some(tab) = info["tab_id"].as_str() {
        client.request("tab.focus", json!({"tab_id": tab}))?;
    }
    client.request("pane.focus", json!({"pane_id": pane})).map(|_| "herdr")
}

/// Focuses Herdr when available, else falls back to Terminal.app / iTerm2 via tty.
pub fn focus_any(clip: &Value) -> Result<&'static str, String> {
    if clip["hc_terminal"].is_string() || clip["herdr_pane"].is_string() || !clip["tty"].is_string() {
        return focus(clip);
    }
    if let Some(tty) = clip["tty"].as_str().filter(|s| s.starts_with("/dev/")) {
        if let Some(which) = focus_tty_terminal(tty) {
            return Ok(which);
        }
    }
    Err("clip was not queued from herdr or a running terminal tab".into())
}

fn as_applescript_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn focus_tty_terminal(tty: &str) -> Option<&'static str> {
    let target = as_applescript_str(tty);
    let script = format!(
        r#"if application "Terminal" is running then
  tell application "Terminal"
    repeat with w in windows
      repeat with t in tabs of w
        if tty of t is {target} then
          set selected of t to true
          set index of w to 1
          activate
          return "terminal"
        end if
      end repeat
    end repeat
  end tell
end if
if application "iTerm2" is running then
  tell application "iTerm2"
    repeat with w in windows
      repeat with t in tabs of w
        repeat with s in sessions of t
          if tty of s is {target} then
            select w
            select t
            select s
            activate
            return "iterm2"
          end if
        end repeat
      end repeat
    end repeat
  end tell
end if
return """#
    );
    let out = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    match String::from_utf8_lossy(&out.stdout).trim() {
        "terminal" => Some("terminal"),
        "iterm2" => Some("iterm2"),
        _ => None,
    }
}

/// `herdr-app do agent.focus` switches space and tab too; plain terminals take `pane.focus`.
fn focus_app(term: &str) -> Result<(), String> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    // The menu bar app runs this with launchd's bare PATH.
    let bin = [
        home.join(".local/bin/herdr-app"),
        PathBuf::from("/Applications/Herdr.app/Contents/MacOS/Herdr"),
        PathBuf::from("/Applications/Herdr.app/Contents/MacOS/herdr-app"),
    ]
    .into_iter()
    .find(|p| p.exists())
    .unwrap_or_else(|| PathBuf::from("herdr-app"));
    let run = |cmd: &str| {
        Command::new(&bin)
            .args(["do", cmd, "--terminal", term])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("herdr-app: {e}"))
    };
    let out = run("agent.focus")?;
    if out.status.success() {
        return Ok(());
    }
    let out = run("pane.focus")?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!("herdr-app: {}", String::from_utf8_lossy(&out.stdout).trim()))
}

/// `agent-clip focus ID [--any]`: used by the menu bar app (herdr only) or interactively (`--any`).
pub fn cmd_focus(args: &[String]) {
    let a = super::parse(args, &[("", "any", false)], false);
    a.max_pos(1);
    let Some(id) = a.pos.first() else {
        super::usage_error("the following arguments are required: id")
    };
    let s = Store::load_for_ids(&paths(), &[id]);
    let val = s.value(s.find(id));
    let res = if a.flag("any") { focus_any(&val) } else { focus(&val) };
    match res {
        Ok(which) => println!("{which}"),
        Err(e) => super::die(&e),
    }
}

/// `agent-clip herdr-sync`: errors go to stderr, but never fail the hook that called it.
pub fn cmd_sync(args: &[String]) {
    super::parse(args, &[], false).max_pos(0);
    if let Err(e) = sync() {
        eprintln!("agent-clip: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_title_requires_a_complete_thread_name() {
        for title in [
            "Fix copy",
            "Fix copy | project",
            "⠙ Fix copy | project",
            "[  .] Action Required | Fix copy | project",
            "[ ! ] Action Required | Fix copy | project",
            "Action Required | Fix copy | project",
        ] {
            assert!(codex_title_matches(title, "Fix copy"), "{title}");
        }
        for title in [
            "Fix copy again | project",
            "Other | Fix copy",
            "Ignore Action Required | Fix copy | project",
            "Other | Fix copy | project",
        ] {
            assert!(!codex_title_matches(title, "Fix copy"), "{title}");
        }
        assert!(codex_title_matches("⠙ Fix | copy | project", "Fix | copy"));
    }

    #[test]
    fn overlapping_sidebar_requests_get_one_final_refresh() {
        let dir = std::env::temp_dir().join(format!("ac-sync-{}", std::process::id()));
        let mut passes = 0;
        coalesce(&dir, || {
            passes += 1;
            if passes == 1 {
                for _ in 0..3 {
                    coalesce(&dir, || panic!("a second writer acquired the lock"))?;
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(passes, 2);
        fs::remove_file(dir.join(".herdr-sync.lock")).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn sidebar_accepts_null_error_but_reports_real_errors() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let mut rpc = Client::new(Path::new("unused"), SYNC_TIMEOUT);
        rpc.stream = Some(client);
        for (reply, expected) in [
            (json!({"result":{"panes":[]},"error":null}), Ok(json!({"panes":[]}))),
            (
                json!({"error":{"message":"offline"}}),
                Err("herdr: offline".to_string()),
            ),
        ] {
            writeln!(server, "{reply}").unwrap();
            assert_eq!(rpc.request("pane.list", json!({})), expected);
        }
    }
}
