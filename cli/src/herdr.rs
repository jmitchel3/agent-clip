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
const HERDR_APP_TIMEOUT: Duration = Duration::from_secs(3);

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
    for (_, c) in store
        .clips()
        .filter(|(_, c)| c.machine().is_none() && c.pending() && blockers.is_ready(c))
    {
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
    #[serde(default)]
    terminals: HashMap<String, CoreTerminal>,
}

#[derive(Deserialize)]
struct CoreTerminal {
    address: String,
    state: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    last_cwd: Option<String>,
    #[serde(default)]
    labels: HashMap<String, String>,
    status: Option<CoreStatus>,
}

impl CoreTerminal {
    fn effective_cwd(&self) -> Option<&str> {
        self.last_cwd
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.cwd.as_deref().filter(|s| !s.is_empty()))
    }
}

#[derive(Deserialize)]
struct CoreStatus {
    app: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TerminalOrigin {
    pub space_id: Option<String>,
    pub tab_id: Option<String>,
    pub space_name: Option<String>,
}

fn load_core_state() -> Option<CoreState> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"));
    let terminals = fs::read(state.join("herdr-core/default/terminals.json")).ok()?;
    serde_json::from_slice(&terminals).ok()
}

pub fn terminal_origin(address: &str) -> Option<TerminalOrigin> {
    let core = load_core_state()?;
    let term = core.terminals.into_values().find(|t| t.address == address)?;
    let space_id = term.labels.get("herdr.space").filter(|s| !s.is_empty()).cloned();
    let tab_id = term.labels.get("herdr.tab").filter(|s| !s.is_empty()).cloned();
    let space_name = term
        .labels
        .get("where")
        .and_then(|w| w.split(" / ").next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if space_id.is_none() && tab_id.is_none() && space_name.is_none() {
        return None;
    }
    Some(TerminalOrigin {
        space_id,
        tab_id,
        space_name,
    })
}

/// Record a Herdr app terminal, with its space and tab, as a clip's origin.
pub fn insert_terminal(clip: &mut serde_json::Map<String, Value>, address: &str) {
    clip.insert("hc_terminal".into(), address.into());
    let info = terminal_origin(address).unwrap_or_default();
    for (key, value) in [
        ("hc_space", info.space_id),
        ("hc_tab", info.tab_id),
        ("hc_space_name", info.space_name),
    ] {
        if let Some(value) = value {
            clip.insert(key.into(), value.into());
        }
    }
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
    let core = load_core_state()?;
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
    let mut matches = core.terminals.into_values().filter(|t| {
        t.state == "live"
            && t.status.as_ref().and_then(|s| s.app.as_deref()) == Some("codex")
            && codex_title_matches(&t.title, name)
    });
    let address = matches.next()?.address;
    (!address.is_empty() && matches.next().is_none()).then_some(address)
}

#[derive(Deserialize)]
struct AppLs {
    #[serde(default)]
    spaces: Vec<AppSpace>,
}

#[derive(Deserialize)]
struct AppSpace {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    tabs: Vec<AppTab>,
}

#[derive(Deserialize)]
struct AppTab {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    terminals: Vec<AppPaneTerminal>,
}

#[derive(Deserialize)]
struct AppPaneTerminal {
    terminal: String,
    #[serde(default)]
    pane: Option<String>,
    #[serde(default)]
    sub_agents: Vec<Value>,
}

fn sub_agent_contains(val: &Value, term: &str) -> bool {
    if val.as_str() == Some(term) {
        return true;
    }
    if val.get("terminal").and_then(Value::as_str) == Some(term)
        || val.get("address").and_then(Value::as_str) == Some(term)
    {
        return true;
    }
    val.get("sub_agents")
        .and_then(Value::as_array)
        .is_some_and(|kids| kids.iter().any(|k| sub_agent_contains(k, term)))
}

struct LiveLocation<'a> {
    space: &'a AppSpace,
    tab: &'a AppTab,
    pane: Option<&'a str>,
    is_sub_agent: bool,
}

fn find_live_terminal<'a>(spaces: &'a [AppSpace], term: &str) -> Option<LiveLocation<'a>> {
    for space in spaces {
        for tab in &space.tabs {
            for t in &tab.terminals {
                if t.terminal == term {
                    return Some(LiveLocation {
                        space,
                        tab,
                        pane: t.pane.as_deref().filter(|p| !p.is_empty()),
                        is_sub_agent: false,
                    });
                }
                if t.sub_agents.iter().any(|s| sub_agent_contains(s, term)) {
                    return Some(LiveLocation {
                        space,
                        tab,
                        pane: t.pane.as_deref().filter(|p| !p.is_empty()),
                        is_sub_agent: true,
                    });
                }
            }
        }
    }
    None
}

fn is_generic_dir(path: &str) -> bool {
    if path.is_empty() || path == "/" {
        return true;
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let home_id = super::directory_identity(&home);
        if path == home_id {
            return true;
        }
    }
    false
}

fn match_open_space<'a>(
    clip: &Value,
    term: Option<&str>,
    spaces: &'a [AppSpace],
    core_by_addr: &HashMap<&str, &CoreTerminal>,
) -> Option<&'a AppSpace> {
    // 1. Exact saved space ID from when the clip was queued.
    if let Some(saved_space) = clip["hc_space"].as_str().filter(|s| !s.is_empty()) {
        if let Some(space) = spaces.iter().find(|s| s.id == saved_space) {
            return Some(space);
        }
    }
    // 2. Finished or live terminal record still in herdr-core's terminals.json.
    if let Some(addr) = term {
        if let Some(space_id) = core_by_addr
            .get(addr)
            .and_then(|t| t.labels.get("herdr.space"))
            .filter(|s| !s.is_empty())
        {
            if let Some(space) = spaces.iter().find(|s| s.id == space_id.as_str()) {
                return Some(space);
            }
        }
    }
    // 3. Match open spaces on the clip's machine by live terminal directories (space.folder
    // goes stale). Only local terminals report a directory here.
    let clip_cwd = clip["cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| super::directory_identity(Path::new(s)))
        .filter(|s| !is_generic_dir(s));
    let clip_project = clip["project"]
        .as_str()
        .filter(|s| !s.is_empty() && *s != "system" && *s != "misc");
    let clip_space_name = clip["hc_space_name"].as_str().filter(|s| !s.is_empty());

    let mut project_cache: HashMap<String, String> = HashMap::new();
    let mut project_of = |dir: &str| -> String {
        if let Some(p) = project_cache.get(dir) {
            return p.clone();
        }
        let p = detect_project(Path::new(dir));
        project_cache.insert(dir.to_string(), p.clone());
        p
    };

    type SpaceRank = (u8, usize, bool, bool);
    let mut best: Option<(SpaceRank, &'a AppSpace)> = None;
    for space in spaces {
        if space.machine.as_deref() != clip["machine"].as_str() {
            continue;
        }
        let mut live_cwds: Vec<String> = Vec::new();
        for tab in &space.tabs {
            for t in &tab.terminals {
                if let Some(cwd) = core_by_addr.get(t.terminal.as_str()).and_then(|ct| ct.effective_cwd()) {
                    let norm = super::directory_identity(Path::new(cwd));
                    if !is_generic_dir(&norm) {
                        live_cwds.push(norm);
                    }
                }
            }
        }
        let mut tier: u8 = 0;
        let mut matches: usize = 0;
        for dir in &live_cwds {
            let mut t: u8 = 0;
            // A shared parent folder is not a match: it may hold unrelated projects.
            if clip_cwd.as_deref() == Some(dir.as_str()) {
                t = 3;
            } else if clip_project.is_some_and(|proj| project_of(dir).eq_ignore_ascii_case(proj)) {
                t = 2;
            }
            if t > 0 {
                if t > tier {
                    tier = t;
                    matches = 1;
                } else if t == tier {
                    matches += 1;
                }
            }
        }
        // Only consult space.folder when live terminal cwds are unavailable.
        if tier == 0 && live_cwds.is_empty() {
            if let Some(folder) = space
                .folder
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| super::directory_identity(Path::new(s)))
                .filter(|s| !is_generic_dir(s))
            {
                if clip_cwd.as_deref() == Some(folder.as_str()) {
                    tier = 2;
                    matches = 1;
                }
                if tier == 0 {
                    if let Some(proj) = clip_project {
                        if project_of(&folder).eq_ignore_ascii_case(proj) {
                            tier = 1;
                            matches = 1;
                        }
                    }
                }
            }
        }
        let name_exact = clip_space_name.is_some_and(|n| space.name.eq_ignore_ascii_case(n))
            || clip_project.is_some_and(|p| space.name.eq_ignore_ascii_case(p));
        if tier == 0 && name_exact {
            tier = 1;
            matches = 1;
        }
        if tier > 0 {
            let key = (tier, matches, name_exact, space.active);
            if best.is_none_or(|(b, _)| key > b) {
                best = Some((key, space));
            }
        }
    }
    best.map(|(_, s)| s)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusOutcome {
    HerdrAppTerminal {
        space_id: Option<String>,
        space_name: Option<String>,
        tab_name: Option<String>,
    },
    HerdrAppSpace {
        space_id: String,
        space_name: String,
        terminal_closed: bool,
    },
    HerdrTui,
    TerminalApp,
    ITerm2,
}

impl FocusOutcome {
    pub fn summary(&self) -> String {
        match self {
            Self::HerdrAppTerminal { .. } => "herdr-app".into(),
            Self::HerdrAppSpace {
                space_name,
                terminal_closed: true,
                ..
            } => format!("herdr-app (terminal closed; focused space {space_name})"),
            Self::HerdrAppSpace {
                space_name,
                terminal_closed: false,
                ..
            } => format!("herdr-app (focused space {space_name})"),
            Self::HerdrTui => "herdr".into(),
            Self::TerminalApp => "terminal".into(),
            Self::ITerm2 => "iterm2".into(),
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::HerdrAppTerminal {
                space_id,
                space_name,
                tab_name,
            } => json!({
                "kind": "herdr-app",
                "space_id": space_id,
                "space_name": space_name,
                "tab_name": tab_name,
                "terminal_closed": false,
            }),
            Self::HerdrAppSpace {
                space_id,
                space_name,
                terminal_closed,
            } => json!({
                "kind": "herdr-app-space",
                "space_id": space_id,
                "space_name": space_name,
                "terminal_closed": terminal_closed,
            }),
            Self::HerdrTui => json!({"kind": "herdr"}),
            Self::TerminalApp => json!({"kind": "terminal"}),
            Self::ITerm2 => json!({"kind": "iterm2"}),
        }
    }
}

fn has_herdr_app_origin(clip: &Value) -> bool {
    clip["hc_terminal"].is_string() || clip["hc_space"].is_string()
}

fn herdr_app_bin() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    // The menu bar app runs this with launchd's bare PATH.
    [
        home.join(".local/bin/herdr-app"),
        PathBuf::from("/Applications/Herdr.app/Contents/MacOS/Herdr"),
        PathBuf::from("/Applications/Herdr.app/Contents/MacOS/herdr-app"),
    ]
    .into_iter()
    .find(|p| p.exists())
    .unwrap_or_else(|| PathBuf::from("herdr-app"))
}

fn run_herdr_app(bin: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    let child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("herdr-app: {e}"))?;
    let pid = child.id();
    let (done, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(child.wait_with_output());
    });
    // A stuck Herdr must not leave the caller waiting forever.
    match output.recv_timeout(HERDR_APP_TIMEOUT) {
        Ok(out) => out.map_err(|e| format!("herdr-app: {e}")),
        Err(_) => {
            // SAFETY: plain signal to our own child, which the waiting thread has not reported as exited.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            Err("herdr-app did not respond".into())
        }
    }
}

fn herdr_app_error(out: &std::process::Output) -> String {
    let body = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let msg = if !body.trim().is_empty() {
        body.trim()
    } else {
        err.trim()
    };
    format!("herdr-app: {msg}")
}

fn focus_app_direct(bin: &Path, term: &str) -> Result<FocusOutcome, String> {
    let out = run_herdr_app(bin, &["do", "agent.focus", "--terminal", term])?;
    if out.status.success() {
        return Ok(FocusOutcome::HerdrAppTerminal {
            space_id: None,
            space_name: None,
            tab_name: None,
        });
    }
    let out = run_herdr_app(bin, &["do", "pane.focus", "--terminal", term])?;
    if out.status.success() {
        return Ok(FocusOutcome::HerdrAppTerminal {
            space_id: None,
            space_name: None,
            tab_name: None,
        });
    }
    Err(herdr_app_error(&out))
}

fn focus_herdr_app(clip: &Value, term: Option<&str>) -> Result<FocusOutcome, String> {
    let bin = herdr_app_bin();
    let ls_output = run_herdr_app(&bin, &["ls"]);
    let ls = ls_output
        .as_ref()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<AppLs>(&o.stdout).ok());

    if let Some(ls) = ls {
        if let Some(term) = term {
            if let Some(loc) = find_live_terminal(&ls.spaces, term) {
                if !loc.space.active {
                    let out = run_herdr_app(&bin, &["do", "space.select", "--id", &loc.space.id])?;
                    if !out.status.success() {
                        return Err(herdr_app_error(&out));
                    }
                }
                if !loc.tab.active {
                    let out = run_herdr_app(&bin, &["do", "tab.select", "--id", &loc.tab.id])?;
                    if !out.status.success() {
                        return Err(herdr_app_error(&out));
                    }
                }
                let focused = if loc.is_sub_agent {
                    run_herdr_app(&bin, &["do", "agent.focus", "--terminal", term])?
                } else if let Some(pane) = loc.pane {
                    let out = run_herdr_app(&bin, &["do", "pane.focus", "--pane", pane])?;
                    if out.status.success() {
                        out
                    } else {
                        run_herdr_app(&bin, &["do", "pane.focus", "--terminal", term])?
                    }
                } else {
                    let out = run_herdr_app(&bin, &["do", "pane.focus", "--terminal", term])?;
                    if out.status.success() {
                        out
                    } else {
                        run_herdr_app(&bin, &["do", "agent.focus", "--terminal", term])?
                    }
                };
                if !focused.status.success() {
                    return Err(herdr_app_error(&focused));
                }
                return Ok(FocusOutcome::HerdrAppTerminal {
                    space_id: Some(loc.space.id.clone()),
                    space_name: Some(loc.space.name.clone()),
                    tab_name: Some(loc.tab.name.clone()),
                });
            }
        }
        // Origin terminal is closed (or clip had no live terminal); fall back to its open space.
        let core = load_core_state();
        let core_by_addr: HashMap<&str, &CoreTerminal> = core
            .as_ref()
            .map(|c| c.terminals.values().map(|t| (t.address.as_str(), t)).collect())
            .unwrap_or_default();
        if let Some(space) = match_open_space(clip, term, &ls.spaces, &core_by_addr) {
            if !space.active {
                let out = run_herdr_app(&bin, &["do", "space.select", "--id", &space.id])?;
                if !out.status.success() {
                    return Err(herdr_app_error(&out));
                }
            }
            return Ok(FocusOutcome::HerdrAppSpace {
                space_id: space.id.clone(),
                space_name: space.name.clone(),
                terminal_closed: term.is_some() || has_herdr_app_origin(clip),
            });
        }
        return Err("herdr terminal is closed and its space is not open".into());
    }

    // Fallback when herdr-app doesn't answer `ls` with JSON (older builds or minimal stubs).
    let no_window = ls_output
        .as_ref()
        .is_ok_and(|o| !o.status.success() && String::from_utf8_lossy(&o.stderr).contains("no Herdr window"));
    if ls_output.is_ok() && !no_window {
        if let Some(term) = term {
            return focus_app_direct(&bin, term);
        }
    }
    Err(ls_output.map(|o| herdr_app_error(&o)).unwrap_or_else(|e| e))
}

/// Shows the session a clip was queued from in Herdr (Herdr app terminal/space or herdr TUI pane).
pub fn focus_detailed(clip: &Value) -> Result<FocusOutcome, String> {
    if clip["machine"].is_string() {
        // Its tty, pane and Codex thread belong to that machine. Herdr shows its spaces here.
        return focus_herdr_app(clip, clip["hc_terminal"].as_str().filter(|s| !s.is_empty()));
    }
    if let Some(term) = clip["hc_terminal"].as_str().filter(|s| !s.is_empty()) {
        return focus_herdr_app(clip, Some(term));
    }
    if clip["hc_space"].as_str().is_some_and(|s| !s.is_empty()) {
        return focus_herdr_app(clip, None);
    }
    if let Some(pane) = clip["herdr_pane"].as_str() {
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
        return client
            .request("pane.focus", json!({"pane_id": pane}))
            .map(|_| FocusOutcome::HerdrTui);
    }
    // Recover detached Codex clips queued before the title appeared.
    if clip["agent"] == "codex" && !clip["tty"].is_string() {
        if let Some(term) = clip["session_id"].as_str().and_then(codex_terminal) {
            return focus_herdr_app(clip, Some(&term));
        }
    }
    Err("clip was not queued from herdr or its terminal could not be identified".into())
}

/// Focuses Herdr when available (including open space fallback), else Terminal.app / iTerm2 via tty.
pub fn focus_any_detailed(clip: &Value) -> Result<FocusOutcome, String> {
    if clip["machine"].is_string() || has_herdr_app_origin(clip) || clip["herdr_pane"].is_string() {
        return focus_detailed(clip);
    }
    if clip["agent"] == "codex" && !clip["tty"].is_string() {
        if let Ok(outcome) = focus_detailed(clip) {
            return Ok(outcome);
        }
    }
    if let Some(tty) = clip["tty"].as_str().filter(|s| s.starts_with("/dev/")) {
        if let Some(which) = focus_tty_terminal(tty) {
            return Ok(match which {
                "terminal" => FocusOutcome::TerminalApp,
                _ => FocusOutcome::ITerm2,
            });
        }
        // Other terminals (Ghostty, for one) can't be selected by tty from here.
        if tty_in_use(tty) {
            return Err(
                "the clip's terminal is still open, but this terminal app can't be focused from the CLI".into(),
            );
        }
    }
    // Non-Herdr or legacy clip whose project has an open space in Herdr desktop app.
    if let Ok(outcome) = focus_herdr_app(clip, None) {
        return Ok(outcome);
    }
    Err("clip was not queued from herdr or a running terminal tab".into())
}

fn as_applescript_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Whether any process still runs on this tty, so its tab is open.
fn tty_in_use(tty: &str) -> bool {
    Command::new("/bin/ps")
        .args(["-o", "pid=", "-t", tty.trim_start_matches("/dev/")])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|out| !out.stdout.trim_ascii().is_empty())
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

/// `agent-clip focus ID [--any] [--json]`: used by the menu bar app or interactively (`--any`).
pub fn cmd_focus(args: &[String]) {
    let a = super::parse(args, &[("", "any", false), ("", "json", false)], false);
    a.max_pos(1);
    let Some(id) = a.pos.first() else {
        super::usage_error("the following arguments are required: id")
    };
    let s = Store::load_for_ids(&paths(), &[id]);
    let val = s.value(s.find(id));
    let res = if a.flag("any") {
        focus_any_detailed(&val)
    } else {
        focus_detailed(&val)
    };
    match res {
        Ok(outcome) => {
            if a.flag("json") {
                println!("{}", outcome.to_json());
            } else {
                println!("{}", outcome.summary());
            }
        }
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
