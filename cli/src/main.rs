//! agent-clip: shared clipboard of shell commands that AI agents hand to the user.
//!
//! Agents add commands; the user copies them from the menu bar app (or `agent-clip copy`).
//! Nothing is ever deleted: archiving hides an entry from the menu but keeps it in the log,
//! so `agent-clip stats` can surface commands worth turning into aliases or tools.
//!
//! Store: $AGENT_CLIP_DIR/clips.jsonl (default ~/.agent-clip), one JSON object per line.
//! `add` appends a line; every other write rewrites the file atomically under the shared flock.
//! Lines that do not parse are written back verbatim, never dropped.

use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

mod herdr;
mod mcp;
mod pick;
mod remote;
mod run;
mod safety;
mod terminal;
mod waiters;
mod watch;
mod workflow;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const USAGE: &str =
    "usage: agent-clip {add,ls,show,copy,pull,pick,run,edit,next,status,wait,done,failed,requeue,restore,replace,archive,mv-project,projects,stats,focus,remote,herdr-sync,mcp,doctor,completions} ...

Shared clipboard of shell commands that AI agents hand to the user.

  --version              print the installed CLI version
  add [-n NOTE] [-p PROJECT] [--cwd DIR] [--agent NAME] [--group NAME] [--ephemeral] [--ttl DUR] [-- CMD...]
                         add a command (stdin heredoc, or argv after --)
  list, ls [-p PROJECT] [-a] [-l N] [--status S] [--group G] [--agent A] [--search Q] [--json]
                         list clips (-a includes archived)
  show ID [--meta]       print a clip's full command (or full metadata + command)
  copy [ID] [-p PROJECT] [--cd]
                         copy a clip to the macOS clipboard (default: latest)
  pull [ID] [-p PROJECT] [--cwd DIR] [--group NAME] [--cd] [--json | --with-id | --with-token]
                         print and mark inserted; defaults to this exact directory
  next --group NAME [-p PROJECT] [--cwd DIR] [--cd]
                         hand off the earliest unfinished step in a group
  run [ID] [-p PROJECT] [--cwd DIR] [--group NAME] [--capture] [--no-cd] [--yes] [-n NOTE]
                         interactively review and execute in a PTY, recording outcome & timing
  edit ID [-n NOTE]      edit a clip in $EDITOR and save as a new revision
  status ID [--json]     inspect delivery/completion status
  wait ID [--revision N] [--timeout SECONDS] [--agent NAME] [--json]
                         event-driven wait for completion (default 30s; timeout exit code 124)
  done ID [--exit-code N] [--revision N] [--duration-ms N] [-n NOTE] [--edited]
                         record success (or failure for nonzero exit code)
  failed ID [--exit-code N] [--revision N] [--duration-ms N] [-n NOTE] [--edited]
                         record failure (default exit code 1)
  requeue, retry IDS...  retry a clip, preserving its history
  restore IDS...         undo archiving without changing completion status
  replace ID [-n NOTE]   replace from stdin; retain the previous command in history
  pick [-p PROJECT] [--cwd DIR] [--to-pane ID [--keep]] [--herdr]
                         terminal picker; prints the chosen command, or types it
                         into a Herdr pane (--herdr reads the plugin context)
  archive [IDS...] [-p PROJECT] [--copied]
                         hide clips from the menu (kept in the log; skips group steps)
  mv-project OLD NEW     retag clips after a repo rename (archived ones too)
  projects [-a]          list projects with clip counts
  stats [-p PROJECT] [-d DAYS] [-t TOP]
                         frequent commands: alias / tooling candidates
  focus ID [--any]       show the herdr pane/app (or terminal tab with --any) that queued a clip
  remote add NAME [--ssh DEST] [--command CMD]
                         follow clips queued on another machine (NAME from `hc machine ls`, or --ssh)
  remote ls | rm NAME | sync [NAME] | watch
                         show, stop, refresh once, or keep syncing the machines you follow
  herdr-sync             publish pending counts per herdr space ($clips token)
  mcp                    run the built-in stdio MCP server (JSON-RPC 2.0)
  doctor                 check store health, permissions, LaunchAgent, signing, and integrations
  completions SHELL      print shell completion script (zsh | bash | fish)

Clip numbers reset to #1 each month. ID accepts a display number (55 or #55),
a compact month ref (2612-55 or 2026-12#55), a permanent stored ID (@2055), or a clip
on a machine you follow (mini#55).";

fn die(msg: &str) -> ! {
    eprintln!("agent-clip: {msg}");
    exit(1)
}

fn usage_error(msg: &str) -> ! {
    eprintln!("{}\nagent-clip: error: {msg}", USAGE.lines().next().unwrap());
    exit(2)
}

fn emit(s: &str) {
    // Ignore EPIPE (`agent-clip list | head`).
    let _ = io::stdout().lock().write_all(s.as_bytes());
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// MARK: - Store

struct Paths {
    dir: PathBuf,
    store: PathBuf,
}

fn paths() -> Paths {
    let dir = std::env::var_os("AGENT_CLIP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".agent-clip"));
    Paths {
        store: dir.join("clips.jsonl"),
        dir,
    }
}

/// Exclusive flock on `.lock`, shared with the menu bar app; released when dropped.
struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn lock(p: &Paths) -> Lock {
    try_lock(p).unwrap_or_else(|e| die(&e))
}

pub type FileStamp = Option<(u64, u64, Option<SystemTime>)>;

pub fn file_stamp(p: &Path) -> FileStamp {
    fs::metadata(p).ok().map(|m| (m.ino(), m.len(), m.modified().ok()))
}

fn try_lock(p: &Paths) -> Result<Lock, String> {
    if !p.dir.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&p.dir)
            .map_err(|e| format!("cannot create store directory: {e}"))?;
    }
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(p.dir.join(".lock"))
        .map_err(|e| format!("cannot open lock: {e}"))?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("cannot acquire lock: {}", io::Error::last_os_error()));
    }
    Ok(Lock(f))
}

/// Only the fields the CLI reads; everything else stays in the raw line.
#[derive(Clone, Deserialize, Default)]
#[serde(default)]
struct Clip {
    id: Option<i64>,
    display_id: Option<i64>,
    period: Option<String>,
    ts: Option<f64>,
    project: Option<String>,
    note: Option<String>,
    cmd: Option<String>,
    copies: Option<Vec<IgnoredAny>>,
    archived: Option<bool>,
    cwd: Option<String>,
    worktree: Option<String>,
    branch: Option<String>,
    agent: Option<String>,
    group: Option<String>,
    status: Option<String>,
    revision: Option<u64>,
    sensitive: Option<bool>,
    ephemeral: Option<bool>,
    expires_at: Option<f64>,
    redacted: Option<bool>,
    updated_at: Option<f64>,
    machine: Option<String>,
}

/// A monthly number can be reused. Only this pair identifies the command that was reviewed.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct ReviewKey {
    id: i64,
    revision: u64,
}

impl Clip {
    fn id(&self) -> i64 {
        self.id.unwrap_or(-1)
    }
    fn display_id(&self) -> i64 {
        self.display_id.unwrap_or_else(|| self.id())
    }
    fn period(&self) -> Option<String> {
        self.period
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| self.ts.filter(|&t| t > 0.0).map(local_ym))
    }
    fn short_id(&self) -> Option<String> {
        format_short_id(self.display_id(), self.period().as_deref())
    }
    fn label(&self, cur_period: &str) -> String {
        let label = format_clip_label(self.display_id(), self.period().as_deref(), cur_period);
        machine_label(self.machine(), label)
    }
    fn label_with_short(&self) -> String {
        let label = format_label_with_short(self.display_id(), self.period().as_deref());
        machine_label(self.machine(), label)
    }
    /// The machine that owns this clip, or None for clips queued here.
    fn machine(&self) -> Option<&str> {
        self.machine.as_deref().filter(|s| !s.is_empty())
    }
    /// Commands from another machine must never be loaded into a shell on this one.
    fn require_local(&self) -> Result<(), String> {
        match self.machine() {
            None => Ok(()),
            Some(machine) => Err(format!(
                "{} runs on {machine}; copy it, or jump to its terminal with: agent-clip focus @{}",
                self.label(&current_period()),
                self.id()
            )),
        }
    }
    fn cli_ref(&self, cur_period: &str) -> String {
        match self.period() {
            Some(ref p) if p != cur_period => self.short_id().unwrap_or_else(|| format!("{p}#{}", self.display_id())),
            _ => self.display_id().to_string(),
        }
    }
    fn ts(&self) -> f64 {
        self.ts.unwrap_or(0.0)
    }
    fn project(&self) -> &str {
        self.project.as_deref().unwrap_or("")
    }
    fn note(&self) -> &str {
        if self.unavailable() {
            ""
        } else {
            self.note.as_deref().unwrap_or("")
        }
    }
    fn review_key(&self) -> ReviewKey {
        ReviewKey {
            id: self.id(),
            revision: self.revision(),
        }
    }
    fn redacted(&self) -> bool {
        self.redacted == Some(true) || (self.ephemeral() && matches!(self.state(), "succeeded" | "failed"))
    }
    fn unavailable(&self) -> bool {
        self.is_expired() || self.redacted()
    }
    fn available_command(&self) -> Result<&str, &'static str> {
        if self.is_expired() {
            return Err("clip expired; replace it or archive it");
        }
        if self.redacted() {
            return Err("clip was redacted; replace it or archive it");
        }
        self.cmd
            .as_deref()
            .filter(|cmd| !cmd.trim().is_empty() && !cmd.contains('\0'))
            .ok_or("clip has no usable command")
    }
    fn cmd(&self) -> &str {
        self.available_command().unwrap_or("[redacted]")
    }
    fn copies(&self) -> usize {
        self.copies.as_ref().map_or(0, Vec::len)
    }
    fn archived(&self) -> bool {
        self.archived.unwrap_or(false)
    }
    fn cwd(&self) -> &str {
        self.cwd.as_deref().unwrap_or("")
    }
    fn worktree(&self) -> &str {
        self.worktree.as_deref().unwrap_or("")
    }
    fn branch(&self) -> &str {
        self.branch.as_deref().unwrap_or("")
    }
    fn agent(&self) -> &str {
        self.agent.as_deref().unwrap_or("unknown")
    }
    fn group(&self) -> Option<&str> {
        self.group.as_deref().filter(|s| !s.is_empty())
    }
    fn state(&self) -> &str {
        self.status
            .as_deref()
            .unwrap_or_else(|| if self.copies() > 0 { "copied" } else { "queued" })
    }
    fn pending(&self) -> bool {
        !self.archived() && self.state() == "queued" && self.available_command().is_ok()
    }
    fn revision(&self) -> u64 {
        self.revision.unwrap_or(0)
    }
    fn sensitive(&self) -> bool {
        self.sensitive.unwrap_or(false)
    }
    fn ephemeral(&self) -> bool {
        self.ephemeral.unwrap_or(false)
    }
    fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|exp| exp > 0.0 && now() >= exp)
    }
}

/// Converts `"2026-12"` -> `"2612"`.
pub fn period_yymm(period: &str) -> Option<String> {
    let b = period.as_bytes();
    if b.len() == 7 && b[4] == b'-' && b[0..4].iter().all(u8::is_ascii_digit) && b[5..7].iter().all(u8::is_ascii_digit)
    {
        return Some(format!("{}{}", &period[2..4], &period[5..7]));
    }
    None
}

/// Compact month-qualified clip reference, e.g. `"2612-55"`.
pub fn format_short_id(display_id: i64, period: Option<&str>) -> Option<String> {
    period.and_then(period_yymm).map(|yymm| format!("{yymm}-{display_id}"))
}

/// Identifies a clip in links. Clips keep it when they sync, unlike their local ID, and a web page
/// can't guess one to swap the clipboard.
fn new_key() -> Result<String, String> {
    let mut bytes = [0u8; 8];
    if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
        return Err(format!("cannot create a clip key: {}", io::Error::last_os_error()));
    }
    Ok(format!("{:016x}", u64::from_ne_bytes(bytes)))
}

/// Opening this copies the clip through the menu bar app.
pub fn clip_link(key: &str) -> String {
    format!("agent-clip://copy/{key}")
}

/// `#55` for the current month; `2611-55` for earlier months.
pub fn format_clip_label(display_id: i64, period: Option<&str>, cur_period: &str) -> String {
    match period {
        Some(p) if !p.is_empty() && p != cur_period => {
            format_short_id(display_id, Some(p)).unwrap_or_else(|| format!("#{display_id} · {p}"))
        }
        _ => format!("#{display_id}"),
    }
}

/// `mini#55` for a clip that belongs to another machine.
pub fn machine_label(machine: Option<&str>, label: String) -> String {
    match machine {
        Some(machine) if label.starts_with('#') => format!("{machine}{label}"),
        Some(machine) => format!("{machine}#{label}"),
        None => label,
    }
}

/// Explicit label that always pairs bare `#55` with its compact code, e.g. `#55 (2612-55)`.
pub fn format_label_with_short(display_id: i64, period: Option<&str>) -> String {
    match format_short_id(display_id, period) {
        Some(short) => format!("#{display_id} ({short})"),
        None => format!("#{display_id}"),
    }
}

fn parse_period_prefix(s: &str) -> Option<String> {
    let b = s.as_bytes();
    if b.len() == 4 && b.iter().all(u8::is_ascii_digit) {
        let mm: u32 = s[2..4].parse().ok()?;
        if (1..=12).contains(&mm) {
            return Some(format!("20{}-{}", &s[0..2], &s[2..4]));
        }
        return None;
    }
    if b.len() == 7 && b[4] == b'-' && b[0..4].iter().all(u8::is_ascii_digit) && b[5..7].iter().all(u8::is_ascii_digit)
    {
        let mm: u32 = s[5..7].parse().ok()?;
        if (1..=12).contains(&mm) {
            return Some(s.to_string());
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipRef {
    Canonical(i64),
    PeriodDisplay(String, i64),
    DisplayOrCanonical(i64),
    /// A display number on another machine, with its month when given.
    Machine(String, Option<String>, i64),
}

impl ClipRef {
    pub fn parse(ident: &str) -> Option<Self> {
        let s = ident.trim();
        if let Some(rest) = s.strip_prefix('@') {
            return rest.parse::<i64>().ok().map(Self::Canonical);
        }
        if let Some((left, right)) = s.split_once('#').or_else(|| s.split_once('/')) {
            if let Some(period) = parse_period_prefix(left) {
                if let Ok(n) = right.parse::<i64>() {
                    return Some(Self::PeriodDisplay(period, n));
                }
            }
        }
        if let Some((machine, rest)) = s.split_once('#').filter(|(left, _)| remote::valid_name(left)) {
            return match Self::parse(rest)? {
                Self::DisplayOrCanonical(n) => Some(Self::Machine(machine.into(), None, n)),
                Self::PeriodDisplay(period, n) => Some(Self::Machine(machine.into(), Some(period), n)),
                _ => None,
            };
        }
        if let Some((left, right)) = s.rsplit_once('-') {
            if let Some(period) = parse_period_prefix(left) {
                if let Ok(n) = right.parse::<i64>() {
                    if n > 0 {
                        return Some(Self::PeriodDisplay(period, n));
                    }
                }
            }
        }
        let raw = s.strip_prefix('#').unwrap_or(s);
        raw.parse::<i64>().ok().map(Self::DisplayOrCanonical)
    }
}

#[derive(Debug, Default, PartialEq)]
struct ScannedHeader {
    id: Option<i64>,
    display_id: Option<i64>,
    period: Option<String>,
    ts: Option<f64>,
    archived: Option<bool>,
    remote: bool,
}

impl ScannedHeader {
    fn effective_display_id(&self) -> Option<i64> {
        self.display_id.or(self.id)
    }

    fn effective_period(&self) -> Option<String> {
        self.period
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| self.ts.filter(|&t| t > 0.0).map(local_ym))
    }

    fn matches_ref(&self, r: &ClipRef) -> bool {
        match r {
            ClipRef::Canonical(id) => self.id == Some(*id),
            ClipRef::PeriodDisplay(period, num) => {
                self.effective_display_id() == Some(*num) && self.effective_period().as_deref() == Some(period.as_str())
            }
            ClipRef::DisplayOrCanonical(num) => self.effective_display_id() == Some(*num) || self.id == Some(*num),
            ClipRef::Machine(_, _, num) => self.remote && self.effective_display_id() == Some(*num),
        }
    }
}

/// Single-pass scan of top-level JSON `"id"`, `"display_id"`, `"period"`, `"ts"`, and `"archived"`
/// fields so archived lines can be skipped without full deserialization while still computing
/// monthly display counters and resolving display/period/canonical references accurately.
fn scan_top_level(raw: &str) -> ScannedHeader {
    let b = raw.as_bytes();
    let n = b.len();
    let mut i = 0;
    let skip_ws = |idx: &mut usize| {
        while *idx < n && matches!(b[*idx], b' ' | b'\t' | b'\n' | b'\r') {
            *idx += 1;
        }
    };
    let is_delim = |idx: usize| idx == n || matches!(b[idx], b',' | b'}' | b' ' | b'\t' | b'\n' | b'\r');
    let scan_i64 = |idx: &mut usize| -> Option<i64> {
        let num_start = *idx;
        if *idx < n && b[*idx] == b'-' {
            *idx += 1;
        }
        let digits_start = *idx;
        while *idx < n && b[*idx].is_ascii_digit() {
            *idx += 1;
        }
        if *idx > digits_start && is_delim(*idx) {
            if let Ok(v) = std::str::from_utf8(&b[num_start..*idx]).unwrap_or("").parse::<i64>() {
                return Some(v);
            }
        }
        *idx = num_start;
        None
    };
    skip_ws(&mut i);
    if i >= n || b[i] != b'{' {
        return ScannedHeader::default();
    }
    i += 1;
    let mut depth: i32 = 1;
    let mut hdr = ScannedHeader::default();
    while i < n && depth > 0 {
        match b[i] {
            b'"' => {
                let start = i + 1;
                i += 1;
                let mut escaped = false;
                while i < n {
                    let c = b[i];
                    if escaped {
                        escaped = false;
                    } else if c == b'\\' {
                        escaped = true;
                    } else if c == b'"' {
                        break;
                    }
                    i += 1;
                }
                if i >= n {
                    return ScannedHeader::default();
                }
                let key = &b[start..i];
                i += 1;
                if depth == 1 {
                    let saved = i;
                    skip_ws(&mut i);
                    if i < n && b[i] == b':' {
                        i += 1;
                        skip_ws(&mut i);
                        if key == b"archived" {
                            if b[i..].starts_with(b"true") && is_delim(i + 4) {
                                hdr.archived = Some(true);
                                i += 4;
                            } else if b[i..].starts_with(b"false") && is_delim(i + 5) {
                                hdr.archived = Some(false);
                                i += 5;
                            }
                        } else if key == b"id" {
                            if let Some(v) = scan_i64(&mut i) {
                                hdr.id = Some(v);
                            }
                        } else if key == b"display_id" {
                            if let Some(v) = scan_i64(&mut i) {
                                hdr.display_id = Some(v);
                            }
                        } else if key == b"machine" {
                            hdr.remote = i + 1 < n && b[i] == b'"' && b[i + 1] != b'"';
                        } else if key == b"ts" {
                            let num_start = i;
                            while i < n && matches!(b[i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                                i += 1;
                            }
                            if i > num_start && is_delim(i) {
                                if let Ok(v) = std::str::from_utf8(&b[num_start..i]).unwrap_or("").parse::<f64>() {
                                    if v.is_finite() {
                                        hdr.ts = Some(v);
                                    }
                                }
                            } else {
                                i = num_start;
                            }
                        } else if key == b"period" && i < n && b[i] == b'"' {
                            let quote_start = i;
                            let val_start = i + 1;
                            i += 1;
                            let mut has_escape = false;
                            let mut esc = false;
                            while i < n {
                                let c = b[i];
                                if esc {
                                    esc = false;
                                } else if c == b'\\' {
                                    esc = true;
                                    has_escape = true;
                                } else if c == b'"' {
                                    break;
                                }
                                i += 1;
                            }
                            if i >= n {
                                return ScannedHeader::default();
                            }
                            let val_end = i;
                            i += 1;
                            if !has_escape {
                                if let Ok(s) = std::str::from_utf8(&b[val_start..val_end]) {
                                    hdr.period = Some(s.to_string());
                                }
                            } else if let Ok(s) = serde_json::from_str::<String>(&raw[quote_start..=val_end]) {
                                hdr.period = Some(s);
                            }
                        }
                    } else {
                        i = saved;
                    }
                }
            }
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    if depth == 0 {
        hdr
    } else {
        ScannedHeader::default()
    }
}

enum LoadMode {
    All,
    ActiveOnly,
    Refs(Vec<ClipRef>),
    ActiveAndRefs(Vec<ClipRef>),
}

struct Entry {
    raw: String,
    id: Option<i64>,
    display_id: Option<i64>,
    period: Option<String>,
    ts: Option<f64>,
    remote: bool,
    clip: Option<Clip>,
}

struct Store {
    entries: Vec<Entry>,
    ends_with_newline: bool,
}

impl Store {
    fn load(p: &Paths) -> Store {
        Self::try_load(p).unwrap_or_else(|e| die(&e))
    }

    fn load_active(p: &Paths) -> Store {
        Self::try_load_mode(p, LoadMode::ActiveOnly).unwrap_or_else(|e| die(&e))
    }

    fn try_load_active(p: &Paths) -> Result<Store, String> {
        Self::try_load_mode(p, LoadMode::ActiveOnly)
    }

    fn load_for_ids(p: &Paths, ids: &[&str]) -> Store {
        Self::try_load_for_ids(p, ids).unwrap_or_else(|e| die(&e))
    }

    fn try_load_for_ids(p: &Paths, ids: &[&str]) -> Result<Store, String> {
        let parsed: Vec<ClipRef> = ids.iter().filter_map(|s| ClipRef::parse(s)).collect();
        if parsed.len() != ids.len() {
            return Self::try_load(p);
        }
        Self::try_load_mode(p, LoadMode::Refs(parsed))
    }

    fn load_active_and_ids(p: &Paths, ids: &[&str]) -> Store {
        let parsed: Vec<ClipRef> = ids.iter().filter_map(|s| ClipRef::parse(s)).collect();
        if parsed.len() != ids.len() {
            return Self::load(p);
        }
        Self::try_load_mode(p, LoadMode::ActiveAndRefs(parsed)).unwrap_or_else(|e| die(&e))
    }

    fn try_load_for_canonical_id(p: &Paths, id: i64) -> Result<Store, String> {
        Self::try_load_mode(p, LoadMode::Refs(vec![ClipRef::Canonical(id)]))
    }

    fn load_for_canonical_id(p: &Paths, id: i64) -> Store {
        Self::try_load_for_canonical_id(p, id).unwrap_or_else(|e| die(&e))
    }

    fn load_active_and_canonical_id(p: &Paths, id: i64) -> Store {
        Self::try_load_active_and_canonical_id(p, id).unwrap_or_else(|e| die(&e))
    }

    fn try_load_active_and_canonical_id(p: &Paths, id: i64) -> Result<Store, String> {
        Self::try_load_mode(p, LoadMode::ActiveAndRefs(vec![ClipRef::Canonical(id)]))
    }

    fn try_load(p: &Paths) -> Result<Store, String> {
        Self::try_load_mode(p, LoadMode::All)
    }

    fn try_load_mode(p: &Paths, mode: LoadMode) -> Result<Store, String> {
        let bytes = match fs::read(&p.store) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("cannot read store: {e}")),
        };
        let entries = bytes
            .split(|&b| b == b'\n')
            .filter_map(|line| {
                let raw = String::from_utf8_lossy(line).trim().to_string();
                if raw.is_empty() {
                    return None;
                }
                let scanned = match mode {
                    LoadMode::All => ScannedHeader::default(),
                    _ => scan_top_level(&raw),
                };
                let should_parse = match &mode {
                    LoadMode::All => true,
                    LoadMode::ActiveOnly => scanned.archived != Some(true),
                    LoadMode::Refs(want) => want.iter().any(|r| scanned.matches_ref(r)),
                    LoadMode::ActiveAndRefs(want) => {
                        scanned.archived != Some(true) || want.iter().any(|r| scanned.matches_ref(r))
                    }
                };
                let clip = if should_parse {
                    serde_json::from_str::<Clip>(&raw).ok().filter(|c| c.id.is_some())
                } else {
                    None
                };
                let id = clip.as_ref().and_then(|c| c.id).or(scanned.id);
                let display_id = clip.as_ref().and_then(|c| c.display_id).or(scanned.display_id);
                let period = clip
                    .as_ref()
                    .and_then(|c| c.period.as_deref().filter(|s| !s.is_empty()).map(String::from))
                    .or(scanned.period);
                let ts = clip.as_ref().and_then(|c| c.ts).or(scanned.ts);
                let remote = clip.as_ref().map_or(scanned.remote, |c| c.machine().is_some());
                Some(Entry {
                    raw,
                    id,
                    display_id,
                    period,
                    ts,
                    remote,
                    clip,
                })
            })
            .collect();
        Ok(Store {
            entries,
            ends_with_newline: bytes.last().is_none_or(|&b| b == b'\n'),
        })
    }

    fn max_id(&self) -> i64 {
        self.entries
            .iter()
            .filter_map(|e| e.id.or_else(|| e.clip.as_ref().and_then(|c| c.id)))
            .max()
            .unwrap_or(0)
    }

    fn max_display_id_for_period(&self, period: &str) -> i64 {
        // A legacy row has a timestamp but no explicit month. Convert the month
        // to local time boundaries just once, even for a mostly archived store.
        let mut bounds = None;
        self.entries
            .iter()
            // Clips from other machines keep the numbers they were given there.
            .filter(|e| !e.remote)
            .filter(|e| {
                if let Some(stored) = e.period.as_deref().filter(|s| !s.is_empty()) {
                    return stored == period;
                }
                let Some(ts) = e.ts.filter(|t| *t > 0.0) else {
                    return false;
                };
                match *bounds.get_or_insert_with(|| local_month_bounds(period)) {
                    Some((start, end)) => ts >= start && ts < end,
                    None => local_ym(ts) == period,
                }
            })
            .filter_map(|e| e.display_id.or(e.id))
            .max()
            .unwrap_or(0)
    }

    /// Parsed clips with their entry index, in file order.
    fn clips(&self) -> impl DoubleEndedIterator<Item = (usize, &Clip)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.clip.as_ref().map(|c| (i, c)))
    }

    fn find_canonical(&self, id: i64) -> Option<usize> {
        self.clips().find(|(_, c)| c.id() == id).map(|(i, _)| i)
    }

    fn reviewed_index(&self, key: ReviewKey) -> Result<usize, String> {
        let i = self
            .find_canonical(key.id)
            .ok_or_else(|| format!("clip @{} no longer exists", key.id))?;
        if self.clip(i).review_key() != key {
            return Err(format!(
                "clip @{} changed since review; review the new command first",
                key.id
            ));
        }
        Ok(i)
    }

    fn try_find(&self, ident: &str) -> Option<usize> {
        let parsed = ClipRef::parse(ident)?;
        match parsed {
            ClipRef::Canonical(id) => self.find_canonical(id),
            // A bare number always means a clip queued here. Other machines reuse the same
            // numbers, so theirs need the machine name.
            ClipRef::PeriodDisplay(period, num) => self
                .clips()
                .rev()
                .find(|(_, c)| {
                    c.machine().is_none() && c.display_id() == num && c.period().as_deref() == Some(period.as_str())
                })
                .map(|(i, _)| i),
            ClipRef::DisplayOrCanonical(num) => {
                // Prefer newest unarchived clip matching display_id, then newest archived
                // clip matching display_id, then fall back to the permanent canonical ID.
                let own = || {
                    self.clips()
                        .rev()
                        .filter(|(_, c)| c.machine().is_none() && c.display_id() == num)
                };
                own()
                    .find(|(_, c)| !c.archived())
                    .or_else(|| own().next())
                    .map(|(i, _)| i)
                    .or_else(|| self.find_canonical(num))
            }
            ClipRef::Machine(machine, period, num) => {
                let theirs = || {
                    self.clips().rev().filter(|(_, c)| {
                        c.machine() == Some(machine.as_str())
                            && c.display_id() == num
                            && (period.is_none() || c.period() == period)
                    })
                };
                theirs()
                    .find(|(_, c)| !c.archived())
                    .or_else(|| theirs().next())
                    .map(|(i, _)| i)
            }
        }
    }

    fn find(&self, ident: &str) -> usize {
        self.try_find(ident)
            .unwrap_or_else(|| die(&format!("no clip with id {ident}")))
    }

    fn clip(&self, i: usize) -> &Clip {
        self.entries[i].clip.as_ref().unwrap()
    }

    fn value(&self, i: usize) -> Value {
        serde_json::from_str(&self.entries[i].raw).unwrap_or(Value::Null)
    }

    /// All command-bearing CLI and MCP views use the same projection. Raw values
    /// are reserved for persistence and internal integration metadata.
    fn public_value(&self, i: usize) -> Value {
        let c = self.clip(i);
        let mut value = self.value(i);
        value.as_object_mut().unwrap().remove("peer");
        value["display_id"] = json!(c.display_id());
        value["revision"] = json!(c.revision());
        value["archived"] = json!(c.archived());
        value["status"] = json!(c.state());
        if let Some(period) = c.period() {
            value["period"] = json!(period);
            if let Some(short) = format_short_id(c.display_id(), Some(&period)) {
                value["short_id"] = json!(short);
            }
        }
        if let Some(link) = value["key"].as_str().map(clip_link) {
            value["link"] = json!(link);
        }
        let expired = c.is_expired();
        if expired {
            value["expired"] = json!(true);
        }
        if expired || c.redacted() {
            workflow::redact(value.as_object_mut().unwrap());
        } else if c.ephemeral() {
            workflow::redact_history(value.as_object_mut().unwrap());
        }
        value
    }

    /// Append a complete row in memory.
    fn push(&mut self, row: &Value) {
        self.entries.push(Entry {
            raw: row.to_string(),
            id: None,
            display_id: None,
            period: None,
            ts: None,
            remote: row["machine"].is_string(),
            clip: None,
        });
        self.replace_value(self.entries.len() - 1, row);
    }

    fn replace_value(&mut self, i: usize, row: &Value) {
        let row = row.as_object().unwrap().clone();
        self.modify(i, |o| *o = row);
    }

    /// Rewrites one entry through a full JSON round trip (key order preserved).
    fn modify(&mut self, i: usize, f: impl FnOnce(&mut Map<String, Value>)) {
        let mut v = self.value(i);
        if let Some(obj) = v.as_object_mut() {
            f(obj);
            let raw = serde_json::to_string(&v).unwrap();
            let clip: Option<Clip> = serde_json::from_value(v).ok();
            self.entries[i].id = clip.as_ref().and_then(|c| c.id).or(self.entries[i].id);
            self.entries[i].display_id = clip.as_ref().and_then(|c| c.display_id).or(self.entries[i].display_id);
            self.entries[i].period = clip
                .as_ref()
                .and_then(|c| c.period.as_deref().filter(|s| !s.is_empty()).map(String::from))
                .or_else(|| self.entries[i].period.clone());
            self.entries[i].ts = clip.as_ref().and_then(|c| c.ts).or(self.entries[i].ts);
            self.entries[i].clip = clip;
            self.entries[i].raw = raw;
        }
    }

    fn record_copy(&mut self, i: usize) {
        self.record_delivery(i, "copied");
    }

    fn record_delivery(&mut self, i: usize, state: &str) {
        let ts = now();
        let prior = self.clip(i).state().to_string();
        let terminal = matches!(prior.as_str(), "succeeded" | "failed");
        let next = if terminal { prior.as_str() } else { state };
        self.modify(i, |o| {
            match o.get_mut("copies").and_then(Value::as_array_mut) {
                Some(a) => a.push(json!(ts)),
                None => {
                    o.insert("copies".into(), json!([ts]));
                }
            }
            if !terminal {
                o.insert("status".into(), json!(state));
            }
            o.insert("updated_at".into(), json!(ts));
            workflow::event_transition(o, state, &prior, next, ts);
        });
    }

    fn save(&self, p: &Paths) {
        self.try_save(p).unwrap_or_else(|e| die(&e));
    }

    fn try_save(&self, p: &Paths) -> Result<(), String> {
        let mut buf = String::with_capacity(self.entries.iter().map(|e| e.raw.len() + 1).sum());
        for e in &self.entries {
            buf.push_str(&e.raw);
            buf.push('\n');
        }
        let tmp = p.dir.join(format!("clips.{}.tmp", std::process::id()));
        let res = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(buf.as_bytes())?;
                f.sync_all()
            })
            .and_then(|_| fs::rename(&tmp, &p.store));
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res.map_err(|e| format!("cannot write store: {e}"))
    }

    fn append(&self, p: &Paths, line: &str) -> Result<(), String> {
        let sep = if self.ends_with_newline { "" } else { "\n" };
        let res = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&p.store)
            .and_then(|mut f| f.write_all(format!("{sep}{line}\n").as_bytes()));
        res.map_err(|e| format!("cannot write store: {e}"))
    }
}

// MARK: - Detection

/// Absolute identity for a working directory. Normalize missing paths lexically too, so
/// an archived clip remains addressable after its worktree has been removed.
fn directory_identity(path: &Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let resolved = fs::canonicalize(&absolute).unwrap_or_else(|_| {
        let mut out = PathBuf::new();
        for part in absolute.components() {
            match part {
                std::path::Component::ParentDir => {
                    out.pop();
                }
                std::path::Component::CurDir => {}
                _ => out.push(part.as_os_str()),
            }
        }
        out
    });
    resolved.to_string_lossy().into_owned()
}

fn same_directory(left: &str, right: &str) -> bool {
    if left.is_empty() || right.is_empty() {
        return left == right;
    }
    directory_identity(Path::new(left)) == directory_identity(Path::new(right))
}

/// Project name derived from git common dir:
/// - `.../my-app/.git` -> `my-app`
/// - `.../my-app.git` (bare repo worktree) -> `my-app`
/// - `.../.git/modules/sub-lib` (submodule) -> `sub-lib`
fn project_name_from_common(common: &Path) -> Option<String> {
    let c = fs::canonicalize(common).unwrap_or_else(|_| common.to_path_buf());
    let name = c.file_name()?.to_string_lossy();
    if name == ".git" {
        return c.parent()?.file_name().map(|n| n.to_string_lossy().into_owned());
    }
    let stripped = name.strip_suffix(".git").filter(|s| !s.is_empty()).unwrap_or(&name);
    Some(stripped.to_string())
}

/// Single-pass repository detection: returns `(project, repo, worktree, branch)`.
fn git_context(cwd: &Path) -> (String, String, String, String) {
    for dir in cwd.ancestors() {
        let dotgit = dir.join(".git");
        let Ok(meta) = fs::metadata(&dotgit) else { continue };
        let (gitdir, common) = if meta.is_dir() {
            (dotgit.clone(), Some(dotgit))
        } else {
            let Ok(text) = fs::read_to_string(&dotgit) else {
                continue;
            };
            let Some(path) = text.trim().strip_prefix("gitdir:") else {
                continue;
            };
            let gd = dir.join(path.trim());
            let common = Some(match fs::read_to_string(gd.join("commondir")) {
                Ok(c) => gd.join(c.trim_end_matches(['\n', '\r'])),
                Err(_) => gd.clone(),
            });
            (gd, common)
        };
        let Ok(head) = fs::read_to_string(gitdir.join("HEAD")) else {
            continue;
        };
        let Some(common) = common else { continue };
        let project = project_name_from_common(&common).unwrap_or_else(|| {
            dir.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "misc".into())
        });
        let branch = head
            .trim()
            .strip_prefix("ref: refs/heads/")
            .map(String::from)
            .unwrap_or_else(|| format!("detached:{}", head.trim().chars().take(12).collect::<String>()));
        return (project, directory_identity(&common), directory_identity(dir), branch);
    }
    let dir = directory_identity(cwd);
    let project = cwd
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "misc".into());
    (project, dir.clone(), dir, String::new())
}

/// Git repo name (worktrees and bare worktrees resolve to the main repo), else the folder name.
/// Read straight from .git so no git process is spawned.
fn detect_project(cwd: &Path) -> String {
    git_context(cwd).0
}

fn detect_agent() -> &'static str {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if set("CLAUDECODE") || set("CLAUDE_CODE_ENTRYPOINT") {
        return "claude";
    }
    let keys: Vec<String> = std::env::vars_os()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    for (prefix, name) in [
        ("CODEX_", "codex"),
        ("GROK_", "grok"),
        ("ANTIGRAVITY_", "antigravity"),
        ("CURSOR_", "cursor"),
        ("GEMINI_", "gemini"),
        ("OPENCODE_", "opencode"),
        ("AIDER_", "aider"),
        ("WINDSURF_", "windsurf"),
        ("CLINE_", "cline"),
        ("AMP_", "amp"),
        ("COPILOT_", "copilot"),
    ] {
        if keys.iter().any(|k| k.starts_with(prefix)) {
            return name;
        }
    }
    "unknown"
}

fn detect_session_id() -> Option<String> {
    for key in [
        "CLAUDE_SESSION_ID",
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "ANTIGRAVITY_CONVERSATION_ID",
        "GEMINI_SESSION_ID",
        "OPENCODE_SESSION_ID",
        "CURSOR_SESSION_ID",
    ] {
        if let Ok(v) = std::env::var(key) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

/// Where the queuing agent runs, so the app can bring that terminal forward: its herdr pane or
/// Herdr app terminal/space, optional agent session ID, and the tty of the nearest ancestor that has one.
fn origin(agent: &str) -> Map<String, Value> {
    let mut m = Map::new();
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(pane) = env("HERDR_PANE_ID") {
        m.insert("herdr_pane".into(), pane.into());
        if let Some(sock) = env("HERDR_SOCKET_PATH") {
            m.insert("herdr_socket".into(), sock.into());
        }
    }
    // Herdr's desktop app (herdr-core terminals).
    let mut hc_term = env("HC_TERMINAL_ID");
    if let Some(term) = hc_term.clone() {
        m.insert("hc_terminal".into(), term.into());
    }
    if let Some(tty) = ancestor_tty() {
        m.insert("tty".into(), tty.into());
    }
    if let Some(session) = detect_session_id() {
        if agent == "codex" && m.is_empty() {
            hc_term = herdr::codex_terminal(&session);
        }
        m.insert("session_id".into(), session.into());
    }
    if let Some(term) = hc_term.as_deref() {
        herdr::insert_terminal(&mut m, term);
    }
    m
}

fn ancestor_tty() -> Option<String> {
    extern "C" {
        fn devname(dev: libc::dev_t, kind: libc::mode_t) -> *const libc::c_char;
    }
    let mut pid = std::process::id() as libc::c_int;
    for _ in 0..64 {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if got != size {
            return None;
        }
        // NODEV (-1) means no controlling terminal.
        if info.e_tdev != u32::MAX && info.e_tdev != 0 {
            let name = unsafe { devname(info.e_tdev as libc::dev_t, libc::S_IFCHR) };
            if !name.is_null() {
                let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy();
                if name != "??" {
                    return Some(format!("/dev/{name}"));
                }
            }
        }
        if info.pbi_ppid <= 1 {
            return None;
        }
        pid = info.pbi_ppid as libc::c_int;
    }
    None
}

fn pbcopy(text: &str) {
    let ok = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            child.stdin.take().unwrap().write_all(text.as_bytes())?;
            child.wait()
        })
        .is_ok_and(|s| s.success());
    if !ok {
        die("pbcopy failed");
    }
}

// MARK: - Text helpers (Python str semantics, so output matches the original CLI)

fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_space)
}

fn py_splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        ) {
            out.push(&s[start..i]);
            start = i + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|&(_, n)| n == '\n') {
                chars.next();
                start += 1;
            }
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn first_line(cmd: &str, width: usize) -> String {
    let lines = py_splitlines(py_strip(cmd));
    let mut line = lines.first().copied().unwrap_or("").to_string();
    if line.chars().count() > width {
        line = line.chars().take(width - 1).collect::<String>() + "…";
    } else if lines.len() > 1 {
        line.push_str(" …");
    }
    line
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// shlex.quote
fn sh_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c)) {
        return s.into();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// shlex.split(s, comments=True) in POSIX mode; Err on an unclosed quote or trailing backslash.
fn shlex_split(s: &str) -> Result<Vec<String>, ()> {
    let mut out = Vec::new();
    let mut chars = s.chars();
    loop {
        let mut token = String::new();
        let mut quoted = false;
        let mut state = ' ';
        let mut escaped_state = 'a';
        let done = loop {
            let c = chars.next();
            match state {
                ' ' => match c {
                    None => break true,
                    Some(' ' | '\t' | '\r' | '\n') => {}
                    Some('#') => {
                        chars.by_ref().find(|&c| c == '\n');
                    }
                    Some('\\') => {
                        escaped_state = 'a';
                        state = '\\';
                    }
                    Some(q @ ('\'' | '"')) => state = q,
                    Some(c) => {
                        token.push(c);
                        state = 'a';
                    }
                },
                '\'' | '"' => {
                    quoted = true;
                    match c {
                        None => return Err(()),
                        Some(c) if c == state => state = 'a',
                        Some('\\') if state == '"' => {
                            escaped_state = '"';
                            state = '\\';
                        }
                        Some(c) => token.push(c),
                    }
                }
                '\\' => match c {
                    None => return Err(()),
                    Some(c) => {
                        if escaped_state == '"' && c != '\\' && c != '"' {
                            token.push('\\');
                        }
                        token.push(c);
                        state = escaped_state;
                    }
                },
                _ => match c {
                    None => break true,
                    Some(' ' | '\t' | '\r' | '\n') => break false,
                    Some('#') => {
                        chars.by_ref().find(|&c| c == '\n');
                        break false;
                    }
                    Some(q @ ('\'' | '"')) => state = q,
                    Some('\\') => {
                        escaped_state = 'a';
                        state = '\\';
                    }
                    Some(c) => token.push(c),
                },
            }
        };
        if !token.is_empty() || quoted {
            out.push(token);
        }
        if done {
            return Ok(out);
        }
    }
}

fn head_tokens(cmd: &str, n: usize) -> String {
    let stripped = py_strip(cmd);
    let toks = py_splitlines(stripped)
        .first()
        .ok_or(())
        .and_then(|l| shlex_split(l))
        .unwrap_or_else(|_| {
            stripped
                .split(py_space)
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect()
        });
    let env_assign = |t: &str| {
        let w = t.chars().take_while(|&c| word_char(c)).count();
        w > 0 && t.chars().nth(w) == Some('=')
    };
    toks.iter()
        .filter(|t| !env_assign(t))
        .take(n)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Collapse whitespace and blank out obvious variable parts so near-duplicates group together.
fn normalize(cmd: &str) -> String {
    let mut collapsed = String::with_capacity(cmd.len());
    let mut in_space = false;
    for c in py_strip(cmd).chars() {
        if py_space(c) {
            if !in_space {
                collapsed.push(' ');
            }
            in_space = true;
        } else {
            collapsed.push(c);
            in_space = false;
        }
    }

    let chars: Vec<char> = collapsed.chars().collect();
    let mut strs = String::with_capacity(collapsed.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' {
            if let Some(j) = chars[i + 1..].iter().position(|&d| d == c) {
                strs.push_str("<str>");
                i += j + 2;
                continue;
            }
        }
        strs.push(c);
        i += 1;
    }

    let hashes = map_words(&strs, |w| {
        let n = w.chars().count();
        ((7..=40).contains(&n) && w.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))).then_some("<hash>")
    });
    map_words(&hashes, |w| w.chars().all(char::is_numeric).then_some("<n>"))
}

/// Replaces whole runs of word characters (regex `\b...\b`) for which `f` returns Some.
fn map_words(s: &str, f: impl Fn(&str) -> Option<&'static str>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut start: Option<usize> = None;
    for (i, c) in s.char_indices().chain(std::iter::once((s.len(), ' '))) {
        let in_word = i < s.len() && word_char(c);
        match (start, in_word) {
            (None, true) => start = Some(i),
            (Some(st), false) => {
                let w = &s[st..i];
                out.push_str(f(w).unwrap_or(w));
                start = None;
            }
            _ => {}
        }
        if !in_word && i < s.len() {
            out.push(c);
        }
    }
    out
}

/// Counter with Python's most_common ordering (ties keep first-seen order).
#[derive(Default)]
struct Tally {
    idx: HashMap<String, usize>,
    items: Vec<(String, usize)>,
}

impl Tally {
    fn add(&mut self, k: String, w: usize) {
        match self.idx.get(&k) {
            Some(&i) => self.items[i].1 += w,
            None => {
                self.idx.insert(k.clone(), self.items.len());
                self.items.push((k, w));
            }
        }
    }
    fn most_common(mut self) -> Vec<(String, usize)> {
        self.items.sort_by(|a, b| b.1.cmp(&a.1));
        self.items
    }
}

fn local_ym(ts: f64) -> String {
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:04}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1)
}

/// Return the half-open local month interval. Let the system calendar handle
/// December rollover and changes to daylight saving time between the boundaries.
fn local_month_bounds(period: &str) -> Option<(f64, f64)> {
    let (year, month) = period.split_once('-')?;
    let month = month.parse::<i32>().ok().filter(|m| (1..=12).contains(m))?;
    let mut first: libc::tm = unsafe { std::mem::zeroed() };
    first.tm_year = year.parse::<i32>().ok()?.checked_sub(1900)?;
    first.tm_mon = month - 1;
    first.tm_mday = 1;
    first.tm_isdst = -1;
    let mut next = first;
    next.tm_mon += 1;
    let start = unsafe { libc::mktime(&mut first) } as f64;
    let end = unsafe { libc::mktime(&mut next) } as f64;
    // Fall back to the per-row conversion if midnight was ambiguous or unavailable.
    (start > 0.0
        && end > start
        && local_ym(start - 1.0) != period
        && local_ym(start) == period
        && local_ym(end - 1.0) == period
        && local_ym(end) != period)
        .then_some((start, end))
}

pub fn current_period() -> String {
    local_ym(now())
}

fn local_mdhm(ts: f64) -> String {
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!(
        "{:02}-{:02} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// Python's `xs[-limit:]` start index.
fn tail_start(len: usize, limit: i64) -> usize {
    match limit {
        0 => 0,
        l if l > 0 => len.saturating_sub(l as usize),
        l => (l.unsigned_abs() as usize).min(len),
    }
}

// MARK: - Argument parsing

struct Args {
    vals: HashMap<&'static str, String>,
    flags: HashSet<&'static str>,
    pos: Vec<String>,
}

impl Args {
    fn val(&self, k: &str) -> Option<&str> {
        self.vals.get(k).map(String::as_str)
    }
    fn flag(&self, k: &str) -> bool {
        self.flags.contains(k)
    }
    fn int(&self, k: &str, default: i64) -> i64 {
        self.val(k).map_or(default, |v| {
            v.parse()
                .unwrap_or_else(|_| usage_error(&format!("argument --{k}: invalid int value: '{v}'")))
        })
    }
    fn max_pos(&self, n: usize) {
        if self.pos.len() > n {
            usage_error(&format!("unrecognized arguments: {}", self.pos[n..].join(" ")));
        }
    }
}

/// (short, long, takes_value). With `remainder`, the first positional and everything after it
/// is the command (argparse REMAINDER); a leading `--` is dropped.
fn parse(args: &[String], opts: &[(&str, &'static str, bool)], remainder: bool) -> Args {
    let mut a = Args {
        vals: HashMap::new(),
        flags: HashSet::new(),
        pos: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if arg == "--" {
            a.pos.extend(args[i..].iter().cloned());
            break;
        }
        if arg == "-h" || arg == "--help" {
            println!("{USAGE}");
            exit(0);
        }
        let negative_number = arg.len() > 1 && arg[1..].parse::<f64>().is_ok();
        let (opt, inline) = if let Some(long) = arg.strip_prefix("--") {
            let (name, v) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v.to_string())));
            (opts.iter().find(|o| o.1 == name), v)
        } else if arg.starts_with('-') && arg.len() > 1 && !negative_number {
            let end = 1 + arg[1..].chars().next().map_or(0, char::len_utf8);
            let (short, rest) = (&arg[1..end], &arg[end..]);
            (
                opts.iter().find(|o| o.0 == short),
                (!rest.is_empty()).then(|| rest.to_string()),
            )
        } else {
            a.pos.push(arg.clone());
            if remainder {
                a.pos.extend(args[i..].iter().cloned());
                break;
            }
            continue;
        };
        let Some(&(_, long, takes_value)) = opt else {
            usage_error(&format!("unrecognized arguments: {arg}"))
        };
        if takes_value {
            let v = inline.or_else(|| {
                i += 1;
                args.get(i - 1).cloned()
            });
            a.vals.insert(
                long,
                v.unwrap_or_else(|| usage_error(&format!("argument --{long}: expected one argument"))),
            );
        } else if inline.is_some() {
            usage_error(&format!("argument --{long}: ignored explicit argument"));
        } else {
            a.flags.insert(long);
        }
    }
    a
}

const PROJECT: (&str, &str, bool) = ("p", "project", true);

// MARK: - Commands

fn visible<'a>(s: &'a Store, all: bool, project: Option<&'a str>) -> Vec<(usize, &'a Clip)> {
    s.clips()
        .filter(|(_, c)| (all || !c.archived()) && project.is_none_or(|p| c.project() == p))
        .collect()
}

/// `(machine, project, group, canonical_cwd)`: one ordered sequence of steps.
type GroupKey = (Option<String>, String, String, String);

/// Precomputed earliest unfinished clip ID per group so checking readiness across all
/// clips is O(N) instead of O(N²) canonicalizations.
struct GroupBlockers {
    earliest: HashMap<GroupKey, i64>,
    canon: HashMap<String, String>,
}

impl GroupBlockers {
    fn new(store: &Store) -> Self {
        let mut earliest: HashMap<GroupKey, i64> = HashMap::new();
        let mut canon: HashMap<String, String> = HashMap::new();
        for (_, c) in store.clips() {
            let Some(group) = c.group() else { continue };
            let cwd = canon
                .entry(c.cwd().to_string())
                .or_insert_with(|| {
                    if c.cwd().is_empty() {
                        String::new()
                    } else {
                        directory_identity(Path::new(c.cwd()))
                    }
                })
                .clone();
            if c.archived() || c.state() == "succeeded" {
                continue;
            }
            let key = (
                c.machine().map(String::from),
                c.project().to_string(),
                group.to_string(),
                cwd,
            );
            earliest
                .entry(key)
                .and_modify(|id| *id = (*id).min(c.id()))
                .or_insert(c.id());
        }
        Self { earliest, canon }
    }

    fn is_ready(&self, clip: &Clip) -> bool {
        if clip.archived() || clip.available_command().is_err() {
            return false;
        }
        let Some(group) = clip.group() else { return true };
        let cwd = self.canon.get(clip.cwd()).cloned().unwrap_or_else(|| {
            if clip.cwd().is_empty() {
                String::new()
            } else {
                directory_identity(Path::new(clip.cwd()))
            }
        });
        self.earliest
            .get(&(
                clip.machine().map(String::from),
                clip.project().to_string(),
                group.to_string(),
                cwd,
            ))
            .is_none_or(|&min_id| min_id >= clip.id())
    }
}

/// A named sequence is local to its project and exact working directory. Archiving
/// a step deliberately skips it; delivery alone never completes a prerequisite.
fn ready_command(store: &Store, index: usize) -> Result<&str, &'static str> {
    let c = store.clip(index);
    if c.archived() {
        return Err("clip is archived; restore it before handing it off");
    }
    let cmd = c.available_command()?;
    if c.group().is_some() && !GroupBlockers::new(store).is_ready(c) {
        return Err("an earlier group step is unfinished; mark it done or archive it before continuing");
    }
    Ok(cmd)
}

fn require_ready(store: &Store, index: usize) -> &str {
    ready_command(store, index).unwrap_or_else(|e| die(e))
}

fn wrap_with_cd(cmd: &str, clip_cwd: &str, current_cwd: &str) -> String {
    if clip_cwd.is_empty() || same_directory(clip_cwd, current_cwd) {
        return cmd.to_string();
    }
    // Guard the entire script, including lists, OR branches, background jobs and heredocs.
    if cmd.contains(['\n', ';', '&', '|']) {
        format!("cd {} && {{\n{cmd}\n}}", sh_quote(clip_cwd))
    } else {
        format!("cd {} && {cmd}", sh_quote(clip_cwd))
    }
}

pub struct AddOptions {
    pub cmd: String,
    pub note: String,
    pub project: Option<String>,
    pub cwd: PathBuf,
    pub agent: Option<String>,
    pub group: Option<String>,
    pub ephemeral: bool,
    pub expires_at: Option<f64>,
}

pub struct AddedClip {
    pub id: i64,
    pub display_id: i64,
    pub period: String,
    pub project: String,
    pub already_queued: bool,
    pub revision: u64,
    pub key: String,
    pub safety: safety::SafetyReport,
}

pub fn add_clip_record(opts: AddOptions) -> Result<AddedClip, String> {
    if opts.cmd.contains('\0') {
        return Err("command contains a NUL byte".into());
    }
    let run_dir = PathBuf::from(directory_identity(&opts.cwd));
    let (detected_project, repo, worktree, branch) = git_context(&run_dir);
    let project = opts.project.unwrap_or(detected_project);
    let cwd = run_dir.to_string_lossy().into_owned();
    let report = safety::analyze(&opts.cmd);
    let agent = opts
        .agent
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| detect_agent().to_string());
    // Resolve optional terminal metadata before taking the shared store lock.
    let mut source = origin(&agent);

    let p = paths();
    let _lock = try_lock(&p)?;
    let mut store = Store::try_load_active(&p)?;
    let ts = now();
    let period = local_ym(ts);
    let duplicate = store
        .clips()
        .rev()
        .find(|(_, c)| {
            c.pending()
                && c.machine().is_none()
                && c.project() == project
                && c.cmd() == opts.cmd
                && c.group() == opts.group.as_deref()
                && same_directory(c.cwd(), &cwd)
        })
        .map(|(i, _)| i);
    if let Some(i) = duplicate {
        // A repeat request can tighten retention. It never extends an existing TTL.
        let dup = store.clip(i);
        let upgrade = opts.ephemeral && !dup.ephemeral();
        let deadline = opts
            .expires_at
            .filter(|&t| dup.expires_at.is_none_or(|old| old <= 0.0 || t < old));
        // The app hides clips with no recent activity, so asking again must bring one back.
        // Skip fresh clips: repeats within a day don't need another write.
        let last_active = store.value(i)["updated_at"].as_f64().unwrap_or(0.0).max(dup.ts());
        let aged = ts - last_active > 86_400.0;
        let known = store.value(i)["key"].as_str().map(String::from);
        let unkeyed = known.is_none();
        let key = known.map_or_else(new_key, Ok)?;
        if upgrade || deadline.is_some() || aged || unkeyed {
            store.modify(i, |o| {
                o.insert("key".into(), json!(key));
                if upgrade {
                    o.insert("ephemeral".into(), json!(true));
                    workflow::redact_history(o);
                }
                if let Some(t) = deadline {
                    o.insert("expires_at".into(), json!(t));
                }
                o.insert("updated_at".into(), json!(ts));
            });
            store.try_save(&p)?;
        }
        let dup = store.clip(i);
        return Ok(AddedClip {
            id: dup.id(),
            revision: dup.revision(),
            display_id: dup.display_id(),
            period: dup.period().unwrap_or(period),
            project,
            already_queued: true,
            key,
            safety: report,
        });
    }
    let id = store.max_id().checked_add(1).ok_or("clip ID limit reached")?;
    let display_id = store
        .max_display_id_for_period(&period)
        .checked_add(1)
        .ok_or("monthly ID limit reached")?;
    let key = new_key()?;
    let mut clip = json!({
        "id": id,
        "key": key,
        "display_id": display_id,
        "period": period,
        "ts": ts,
        "project": project,
        "cwd": cwd,
        "repo": repo,
        "worktree": worktree,
        "branch": branch,
        "agent": agent,
        "note": opts.note,
        "cmd": opts.cmd,
        "copies": [],
        "archived": false,
        "status": "queued",
        "revision": 0,
    });
    if let Some(group) = opts.group {
        clip["group"] = json!(group);
    }
    if report.risk != safety::RiskLevel::None {
        clip["risk"] = json!(report.risk.as_str());
    }
    if report.sensitive {
        clip["sensitive"] = json!(true);
    }
    if opts.ephemeral {
        clip["ephemeral"] = json!(true);
    }
    if let Some(exp) = opts.expires_at {
        clip["expires_at"] = json!(exp);
    }
    workflow::event(clip.as_object_mut().unwrap(), "queued");
    clip.as_object_mut().unwrap().append(&mut source);
    store.append(&p, &serde_json::to_string(&clip).unwrap())?;
    Ok(AddedClip {
        id,
        display_id,
        period,
        project,
        already_queued: false,
        revision: 0,
        key,
        safety: report,
    })
}

fn cmd_add(args: &[String]) {
    let a = parse(
        args,
        &[
            ("n", "note", true),
            PROJECT,
            ("", "cwd", true),
            ("", "agent", true),
            ("", "group", true),
            ("", "ephemeral", false),
            ("", "ttl", true),
        ],
        true,
    );
    let cmd = if !a.pos.is_empty() {
        a.pos.iter().map(|s| sh_quote(s)).collect::<Vec<_>>().join(" ")
    } else if !io::stdin().is_terminal() {
        let mut s = String::new();
        io::stdin()
            .read_to_string(&mut s)
            .unwrap_or_else(|e| die(&format!("cannot read stdin: {e}")));
        s
    } else {
        die("pass the command via stdin (heredoc) or after --")
    };
    let cmd = cmd.trim_matches('\n');
    if py_strip(cmd).is_empty() {
        die("empty command");
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let run_dir = a.val("cwd").map_or(cwd.clone(), |d| cwd.join(d));
    let group = a.val("group").map(str::trim);
    if group == Some("") {
        usage_error("--group must not be empty");
    }
    let expires_at = a.val("ttl").map(|spec| {
        let secs = safety::parse_duration_secs(spec).unwrap_or_else(|e| usage_error(&e));
        now() + secs
    });

    let added = add_clip_record(AddOptions {
        cmd: cmd.to_string(),
        note: a.val("note").unwrap_or("").to_string(),
        project: a.val("project").map(String::from),
        cwd: run_dir,
        agent: a.val("agent").map(String::from),
        group: group.map(String::from),
        ephemeral: a.flag("ephemeral"),
        expires_at,
    })
    .unwrap_or_else(|e| die(&e));

    let cur_period = current_period();
    let label = format_clip_label(added.display_id, Some(&added.period), &cur_period);
    let suffix = if added.already_queued { " (already queued)" } else { "" };
    emit(&format!(
        "agent-clip {label} [{}] {}{suffix}\nLink for your reply: [agent-clip {label}]({})\n",
        added.project,
        first_line(cmd, 70),
        clip_link(&added.key)
    ));
}

fn cmd_list(args: &[String]) {
    let a = parse(
        args,
        &[
            PROJECT,
            ("a", "all", false),
            ("l", "limit", true),
            ("", "status", true),
            ("", "group", true),
            ("", "agent", true),
            ("q", "search", true),
            ("", "json", false),
        ],
        false,
    );
    a.max_pos(0);
    let limit = a.int("limit", 30);
    let p = paths();
    let s = if a.flag("all") {
        Store::load(&p)
    } else {
        Store::load_active(&p)
    };
    let active_waiters = waiters::active_waiters(&p.dir);
    let search_q = a.val("search").map(str::to_lowercase);
    let shown: Vec<_> = visible(&s, a.flag("all"), a.val("project"))
        .into_iter()
        .filter(|(_, c)| a.val("status").is_none_or(|st| c.state() == st))
        .filter(|(_, c)| a.val("group").is_none_or(|g| c.group() == Some(g)))
        .filter(|(_, c)| a.val("agent").is_none_or(|ag| c.agent() == ag))
        .filter(|(_, c)| {
            search_q.as_ref().is_none_or(|q| {
                let hay = format!(
                    "{} {} {} {} {}",
                    c.cmd(),
                    c.note(),
                    c.project(),
                    c.cwd(),
                    c.group().unwrap_or("")
                )
                .to_lowercase();
                q.split_whitespace().all(|tok| hay.contains(tok))
            })
        })
        .collect();
    let shown = &shown[tail_start(shown.len(), limit)..];
    if a.flag("json") {
        let vals: Vec<Value> = shown.iter().map(|&(i, _)| s.public_value(i)).collect();
        emit(&(serde_json::to_string_pretty(&vals).unwrap() + "\n"));
        return;
    }
    let cur_period = current_period();
    let mut out = String::new();
    for (_, c) in shown {
        let mark = if c.archived() {
            "x"
        } else if active_waiters.contains_key(&c.id()) {
            "⏳"
        } else {
            match c.state() {
                "succeeded" => "✓",
                "failed" => "!",
                "copied" | "inserted" => "→",
                _ => "•",
            }
        };
        let note = if c.note().is_empty() {
            String::new()
        } else {
            format!("  ({})", c.note())
        };
        let id_col = match c.period() {
            _ if c.machine().is_some() => format!("{:<7}", c.label(&cur_period)),
            Some(ref period) if period != &cur_period => {
                format!("{:<7}", c.label(&cur_period))
            }
            _ => format!("#{:<4}", c.display_id()),
        };
        out += &format!(
            "{mark} {id_col} {}  [{}] {}{note}  ({})\n",
            local_mdhm(c.ts()),
            c.project(),
            first_line(c.cmd(), 70),
            c.state()
        );
    }
    emit(&out);
}

fn cmd_show(args: &[String]) {
    let a = parse(args, &[("m", "meta", false)], false);
    a.max_pos(1);
    let Some(id) = a.pos.first() else {
        usage_error("the following arguments are required: id")
    };
    let p = paths();
    let s = Store::load_for_ids(&p, &[id]);
    let i = s.find(id);
    let c = s.clip(i);
    if !a.flag("meta") {
        emit(&format!("{}\n", c.cmd()));
        return;
    }
    let cur_period = current_period();
    let val = s.public_value(i);
    let report = safety::analyze(c.cmd());
    let mut out = format!(
        "{} [{}] ({}{})\n",
        c.label(&cur_period),
        c.project(),
        c.state(),
        if c.archived() { ", archived" } else { "" }
    );
    match c.short_id() {
        Some(short) => out += &format!("  Ref:      {short} (@{})\n", c.id()),
        None => out += &format!("  Stored:   @{}\n", c.id()),
    }
    if let Some(link) = val["link"].as_str() {
        out += &format!("  Link:     {link}\n");
    }
    out += &format!("  Queued:   {}\n", local_mdhm(c.ts()));
    out += &format!("  Agent:    {}\n", c.agent());
    if let Some(machine) = c.machine() {
        out += &format!("  Machine:  {machine}\n");
    }
    if !c.cwd().is_empty() {
        out += &format!("  Dir:      {}\n", c.cwd());
    }
    if !c.branch().is_empty() {
        out += &format!("  Branch:   {}\n", c.branch());
    }
    if let Some(g) = c.group() {
        out += &format!("  Group:    {g}\n");
    }
    if !c.note().is_empty() {
        out += &format!("  Note:     {}\n", c.note());
    }
    if report.risk != safety::RiskLevel::None {
        out += &format!("  Risk:     {} ({})\n", report.risk.as_str(), report.reasons.join(", "));
    }
    if let Some(code) = val.get("exit_code").and_then(Value::as_i64) {
        out += &format!("  Exit:     {code}\n");
    }
    if let Some(ms) = val.get("duration_ms").and_then(Value::as_u64) {
        out += &format!("  Duration: {:.2}s\n", ms as f64 / 1000.0);
    }
    if let Some(w) = waiters::active_waiters(&p.dir).get(&c.id()) {
        out += &format!("  Waiting:  {} (pid {})\n", w.agent, w.pid);
    }
    out += &format!("\n{}\n", c.cmd());
    if let Some(tail) = val.get("output_tail").and_then(Value::as_str) {
        out += &format!("\n--- output tail ---\n{tail}\n");
    }
    emit(&out);
}

fn cmd_copy(args: &[String]) {
    let a = parse(args, &[PROJECT, ("", "cd", false)], false);
    a.max_pos(1);
    let p = paths();
    let _lock = lock(&p);
    let mut s = match a.pos.first() {
        Some(id) => Store::load_active_and_ids(&p, &[id]),
        None => Store::load_active(&p),
    };
    let i = match a.pos.first() {
        Some(id) => s.find(id),
        None => {
            let blockers = GroupBlockers::new(&s);
            visible(&s, false, a.val("project"))
                .into_iter()
                .rev()
                .find(|(_, c)| c.machine().is_none() && blockers.is_ready(c))
                .map(|(i, _)| i)
                .unwrap_or_else(|| die("nothing to copy"))
        }
    };
    let command = require_ready(&s, i);
    let text = if a.flag("cd") {
        // The same path on another machine is a different directory.
        let cur = match s.clip(i).machine() {
            None => directory_identity(&std::env::current_dir().unwrap_or_default()),
            Some(_) => String::new(),
        };
        wrap_with_cd(command, s.clip(i).cwd(), &cur)
    } else {
        command.to_string()
    };
    pbcopy(&text);
    s.record_copy(i);
    s.save(&p);
    let c = s.clip(i);
    emit(&format!("copied {}: {}\n", c.label_with_short(), first_line(&text, 70)));
}

/// Print a clip (default: newest uncopied for the cwd's project) and record it as used.
fn cmd_pull(args: &[String]) {
    cmd_pull_mode(args, false);
}

fn cmd_pull_mode(args: &[String], next: bool) {
    let a = parse(
        args,
        &[
            PROJECT,
            ("", "cwd", true),
            ("", "group", true),
            ("", "cd", false),
            ("", "json", false),
            ("", "with-id", false),
            ("", "with-token", false),
        ],
        false,
    );
    a.max_pos(1);
    if next && a.val("group").is_none() {
        usage_error("next requires --group NAME");
    }
    if next && !a.pos.is_empty() {
        usage_error("next selects a group step; omit the clip ID");
    }
    if a.val("group").is_some_and(|g| g.trim().is_empty()) {
        usage_error("--group must not be empty");
    }
    if ["json", "with-id", "with-token"]
        .iter()
        .filter(|flag| a.flag(flag))
        .count()
        > 1
    {
        usage_error("choose --json, --with-id, or --with-token");
    }
    let p = paths();
    let _lock = lock(&p);
    let mut s = match a.pos.first() {
        Some(id) => Store::load_active_and_ids(&p, &[id]),
        None => Store::load_active(&p),
    };
    let caller_cwd = directory_identity(
        &std::env::current_dir().unwrap_or_else(|e| die(&format!("cannot determine current directory: {e}"))),
    );
    let selection_cwd = a
        .val("cwd")
        .map(|dir| directory_identity(Path::new(dir)))
        .unwrap_or_else(|| caller_cwd.clone());
    let i = match a.pos.first() {
        Some(id) => s.find(id),
        None => {
            let project = a
                .val("project")
                .map_or_else(|| detect_project(Path::new(&selection_cwd)), String::from);
            let local = a.val("cwd").is_some() || a.val("project").is_none();
            let blockers = GroupBlockers::new(&s);
            let mut all_project = visible(&s, false, Some(&project));
            all_project.retain(|(_, c)| c.machine().is_none());
            let shown: Vec<_> = all_project
                .iter()
                .copied()
                .filter(|(_, c)| {
                    (!local || c.cwd().is_empty() || same_directory(c.cwd(), &selection_cwd))
                        && a.val("group").is_none_or(|group| c.group() == Some(group))
                        && blockers.is_ready(c)
                })
                .collect();
            let pick = if next || a.val("group").is_some() {
                shown
                    .iter()
                    .filter(|(_, c)| c.state() != "succeeded")
                    .min_by_key(|(_, c)| c.id())
            } else {
                shown.iter().rev().find(|(_, c)| c.pending()).or_else(|| {
                    shown
                        .iter()
                        .rev()
                        .find(|(_, c)| matches!(c.state(), "copied" | "inserted"))
                })
            }
            .map(|&(i, _)| i);
            pick.unwrap_or_else(|| {
                if local {
                    let elsewhere: Vec<_> = all_project
                        .iter()
                        .rev()
                        .filter(|(_, c)| {
                            c.pending()
                                && blockers.is_ready(c)
                                && a.val("group").is_none_or(|g| c.group() == Some(g))
                                && !c.cwd().is_empty()
                                && !same_directory(c.cwd(), &selection_cwd)
                        })
                        .collect();
                    if !elsewhere.is_empty() {
                        let cur_period = current_period();
                        let summary: Vec<String> = elsewhere
                            .iter()
                            .take(3)
                            .map(|(_, c)| format!("{} ({})", c.label(&cur_period), c.cwd()))
                            .collect();
                        let first_ref = elsewhere[0].1.cli_ref(&cur_period);
                        die(&format!(
                            "nothing queued in {selection_cwd} ({} queued elsewhere in {project}: {} — run 'ac {first_ref}' or 'ac -p {project}')",
                            elsewhere.len(),
                            summary.join(", ")
                        ));
                    }
                }
                die(&format!("nothing queued for {project}"))
            })
        }
    };
    let command = require_ready(&s, i);
    let c = s.clip(i);
    c.require_local().unwrap_or_else(|e| die(&e));
    let delivered_cmd = if a.flag("cd") {
        wrap_with_cd(command, c.cwd(), &caller_cwd)
    } else {
        command.to_string()
    };
    let out = if a.flag("json") {
        serde_json::to_string(&json!({
            "id": c.id(),
            "display_id": c.display_id(),
            "period": c.period(),
            "short_id": c.short_id(),
            "revision": c.revision(),
            "cmd": delivered_cmd,
            "cwd": c.cwd(),
            "project": c.project(),
            "group": c.group()
        }))
        .unwrap()
            + "\n"
    } else if a.flag("with-token") {
        format!("{}:{}\n{}\n", c.id(), c.revision(), delivered_cmd)
    } else if a.flag("with-id") {
        format!("{}\n{}\n", c.id(), delivered_cmd)
    } else {
        format!("{}\n", delivered_cmd)
    };
    io::stdout()
        .lock()
        .write_all(out.as_bytes())
        .unwrap_or_else(|e| die(&format!("cannot deliver command: {e}")));
    s.record_delivery(i, "inserted");
    s.save(&p);
}

fn cmd_archive(args: &[String]) {
    let a = parse(args, &[PROJECT, ("", "copied", false)], false);
    let p = paths();
    let _lock = lock(&p);
    let mut s = if a.pos.is_empty() {
        Store::load_active(&p)
    } else {
        let refs: Vec<&str> = a.pos.iter().map(String::as_str).collect();
        Store::load_for_ids(&p, &refs)
    };
    let mut targets: Vec<usize> = if a.pos.is_empty() {
        // Bulk archiving covers this machine. Name another machine's clips to archive them.
        visible(&s, false, a.val("project"))
            .iter()
            .filter(|(_, c)| c.machine().is_none())
            .map(|&(i, _)| i)
            .collect()
    } else {
        a.pos.iter().map(|id| s.find(id)).collect()
    };
    targets.sort_unstable();
    targets.dedup();
    if a.flag("copied") {
        targets.retain(|&i| s.clip(i).state() != "queued");
    }
    let mut count = 0;
    for i in targets {
        if workflow::archive_clip(&mut s, i) {
            count += 1;
        }
    }
    if count > 0 {
        s.save(&p);
    }
    emit(&format!("archived {count} clip(s)\n"));
}

/// Retag every clip (archived ones too, so stats stay grouped) after a repo rename.
fn cmd_mv_project(args: &[String]) {
    let a = parse(args, &[], false);
    a.max_pos(2);
    let [old, new] = [0, 1].map(|i| {
        a.pos
            .get(i)
            .cloned()
            .unwrap_or_else(|| usage_error("the following arguments are required: old, new"))
    });
    let p = paths();
    let _lock = lock(&p);
    let mut s = Store::load(&p);
    let hits: Vec<usize> = s
        .clips()
        .filter(|(_, c)| c.machine().is_none() && c.project() == old)
        .map(|(i, _)| i)
        .collect();
    for &i in &hits {
        s.modify(i, |o| {
            o.insert("project".into(), Value::String(new.clone()));
        });
    }
    if !hits.is_empty() {
        s.save(&p);
    }
    emit(&format!("moved {} clip(s) from {old} to {new}\n", hits.len()));
}

fn cmd_projects(args: &[String]) {
    let a = parse(args, &[("a", "all", false)], false);
    a.max_pos(0);
    let s = if a.flag("all") {
        Store::load(&paths())
    } else {
        Store::load_active(&paths())
    };
    let mut t = Tally::default();
    for (_, c) in s.clips().filter(|(_, c)| a.flag("all") || !c.archived()) {
        t.add(c.project().to_string(), 1);
    }
    let out: String = t.most_common().iter().map(|(p, n)| format!("{n:>4}  {p}\n")).collect();
    emit(&out);
}

fn cmd_stats(args: &[String]) {
    let a = parse(args, &[PROJECT, ("d", "days", true), ("t", "top", true)], false);
    a.max_pos(0);
    let top = a.int("top", 15).max(0) as usize;
    let days = a.int("days", 0);
    let s = Store::load(&paths());
    let cutoff = now() - days as f64 * 86400.0;
    let clips: Vec<&Clip> = s
        .clips()
        .map(|(_, c)| c)
        .filter(|c| a.val("project").is_none_or(|p| c.project() == p) && (days == 0 || c.ts() >= cutoff))
        .collect();
    if clips.is_empty() {
        emit("no clips\n");
        return;
    }
    let weight = |c: &Clip| 1 + c.copies();
    let mut out = format!(
        "{} clips, {} copies\n\n",
        clips.len(),
        clips.iter().map(|c| c.copies()).sum::<usize>()
    );

    let succeeded = clips.iter().filter(|c| c.state() == "succeeded").count();
    let failed = clips.iter().filter(|c| c.state() == "failed").count();
    out += &format!("Recorded outcomes: {succeeded} succeeded, {failed} failed (copies are handoffs)\n\n");

    let analyzable = |c: &&Clip| !c.sensitive() && !c.ephemeral() && c.available_command().is_ok();
    let clips: Vec<_> = clips.into_iter().filter(analyzable).collect();
    for (title, n) in [("Top programs (adds + copies):", 1), ("\nTop subcommands:", 2)] {
        out += title;
        out.push('\n');
        let mut t = Tally::default();
        for c in &clips {
            t.add(head_tokens(c.cmd(), n), weight(c));
        }
        for (k, n) in t.most_common().into_iter().take(top) {
            out += &format!("  {n:>4}  {k}\n");
        }
    }

    out += "\nRepeated command shapes (alias / script candidates):\n";
    let mut order: Vec<String> = Vec::new();
    let mut shapes: HashMap<String, Vec<&Clip>> = HashMap::new();
    for c in &clips {
        let shape = normalize(c.cmd());
        shapes
            .entry(shape.clone())
            .or_insert_with(|| {
                order.push(shape);
                Vec::new()
            })
            .push(c);
    }
    let mut ranked: Vec<(&String, usize)> = order
        .iter()
        .map(|k| (k, shapes[k].iter().map(|c| weight(c)).sum()))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));
    let mut shown = 0;
    for (shape, w) in ranked {
        let cs = &shapes[shape];
        if cs.len() < 2 {
            continue;
        }
        let mut projects: Vec<&str> = cs.iter().map(|c| c.project()).collect();
        projects.sort_unstable();
        projects.dedup();
        out += &format!(
            "  {w:>4}  {}\n        projects: {}\n",
            first_line(shape, 90),
            projects.join(", ")
        );
        shown += 1;
        if shown >= top {
            break;
        }
    }
    if shown == 0 {
        out += "  (none yet)\n";
    }
    emit(&out);
}

fn cmd_doctor(args: &[String]) {
    parse(args, &[], false).max_pos(0);
    let p = paths();
    let mut out = String::new();
    let mut warnings = 0usize;

    out += &format!("CLI: agent-clip {VERSION} (monthly IDs, groups, revision tokens, PTY runner, MCP)\n");
    out += &format!("Store: {}\n", p.store.display());
    if let Ok(meta) = fs::metadata(&p.store) {
        let mode = meta.permissions().mode() & 0o777;
        let kb = meta.len() as f64 / 1024.0;
        let s = Store::load(&p);
        let total = s.entries.len();
        let active = s.clips().filter(|(_, c)| !c.archived()).count();
        let unparseable = s.entries.iter().filter(|e| e.clip.is_none()).count();
        let cur_period = current_period();
        let next = match s.max_display_id_for_period(&cur_period).checked_add(1) {
            Some(n) => {
                let short = format_short_id(n, Some(&cur_period))
                    .map(|sh| format!(" / {sh}"))
                    .unwrap_or_default();
                format!("next #{n}{short}")
            }
            None => {
                warnings += 1;
                "monthly ID limit reached".to_string()
            }
        };
        out += &format!(
            "  ok: {total} entries ({active} active, {} archived, {unparseable} unparseable), {kb:.1} KB, mode {mode:04o} (period {cur_period}, {next})\n",
            total.saturating_sub(active + unparseable)
        );
        if mode & 0o077 != 0 {
            warnings += 1;
            out += "  warn: store file is readable by group/others; run: chmod 600 ~/.agent-clip/clips.jsonl\n";
        }
    } else {
        out += "  info: store file does not exist yet (created on first add)\n";
    }

    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let app = home.join("Applications/Agent Clip.app");
    if app.exists() {
        let version = Command::new("/usr/bin/plutil")
            .args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"])
            .arg(app.join("Contents/Info.plist"))
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .unwrap_or_else(|| "unknown".to_owned());
        let version = version.trim();
        if version == VERSION {
            out += &format!("  ok: Agent Clip.app {version} matches the CLI\n");
        } else {
            warnings += 1;
            out += &format!(
                "  warn: Agent Clip.app {version} differs from CLI {VERSION}; reinstall both from the same release\n"
            );
        }
        let sig = Command::new("/usr/bin/codesign")
            .args(["-dvv", &app.to_string_lossy()])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
            .unwrap_or_default();
        if sig.contains("Signature=adhoc") {
            warnings += 1;
            out += "  warn: Agent Clip.app is ad-hoc signed (rebuilding via install.sh resets macOS Automation permissions)\n";
            out += "        tip: create a local code-signing cert named \"Agent Clip Local\" in Keychain Access or set AGENT_CLIP_SIGN_IDENTITY\n";
        } else if let Some(auth) = sig.lines().find(|l| l.starts_with("Authority=")) {
            out += &format!("  ok: Agent Clip.app signed ({auth})\n");
        } else {
            out += "  ok: Agent Clip.app installed\n";
        }
    } else {
        warnings += 1;
        out += "  warn: ~/Applications/Agent Clip.app not found (run ./install.sh)\n";
    }

    let uid = unsafe { libc::getuid() };
    let target = format!("gui/{uid}/com.agent-clip");
    let launchd_ok = Command::new("/bin/launchctl")
        .args(["print", &target])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if launchd_ok {
        out += "  ok: LaunchAgent com.agent-clip is loaded\n";
    } else {
        warnings += 1;
        out += "  warn: LaunchAgent com.agent-clip is not loaded (run ./install.sh)\n";
    }

    match herdr::socket() {
        Some(sock) => out += &format!("  ok: herdr socket detected at {}\n", sock.display()),
        None => out += "  info: herdr socket not running (optional)\n",
    }

    match remote::overview(&p) {
        Ok(machines) => {
            for (name, ok, text) in machines {
                warnings += usize::from(!ok);
                out += &format!("  {}: machine {name}: {text}\n", if ok { "ok" } else { "warn" });
            }
        }
        Err(e) => {
            warnings += 1;
            out += &format!("  warn: {e}\n");
        }
    }

    let codex_cfg = home.join(".codex/config.toml");
    if let Ok(text) = fs::read_to_string(&codex_cfg) {
        if text.contains(".agent-clip") || text.contains(p.dir.to_string_lossy().as_ref()) {
            out += "  ok: ~/.codex/config.toml allows the clip store\n";
        } else {
            warnings += 1;
            out += &format!(
                "  warn: ~/.codex/config.toml does not list {} in writable_roots\n",
                p.dir.display()
            );
        }
    }

    let zshrc = home.join(".zshrc");
    if let Ok(text) = fs::read_to_string(&zshrc) {
        if text.contains("agent-clip.zsh") {
            out += "  ok: ~/.zshrc sources agent-clip.zsh\n";
        } else {
            out += "  info: ~/.zshrc does not source shell/agent-clip.zsh (optional `ac` command)\n";
        }
    }

    out += &format!("\nSummary: {warnings} warning(s)\n");
    emit(&out);
}

fn cmd_completions(args: &[String]) {
    let a = parse(args, &[], false);
    a.max_pos(1);
    let Some(shell) = a.pos.first().map(String::as_str) else {
        usage_error("specify shell: zsh, bash, or fish")
    };
    let script = match shell {
        "zsh" => {
            r#"#compdef agent-clip
_agent_clip() {
  local -a cmds
  cmds=(
    'add:Queue a command'
    'ls:List clips'
    'show:Print a clip command'
    'copy:Copy clip to clipboard'
    'pull:Print clip and mark inserted'
    'next:Hand off earliest unfinished group step'
    'run:Interactively review and run in a PTY'
    'edit:Edit a clip in $EDITOR'
    'pick:Open terminal picker'
    'status:Inspect clip state'
    'wait:Wait for recorded outcome'
    'done:Mark clip succeeded'
    'failed:Mark clip failed'
    'requeue:Retry a clip'
    'restore:Undo archive'
    'replace:Replace clip command from stdin'
    'archive:Archive clips'
    'mv-project:Retag project clips'
    'projects:List projects'
    'stats:Frequent command analytics'
    'focus:Focus originating terminal'
    'remote:Follow clips on other machines'
    'herdr-sync:Sync herdr sidebar counts'
    'mcp:Run stdio MCP server'
    'doctor:Check store and integrations'
    'completions:Print shell completion script'
  )
  _describe 'command' cmds
}
compdef _agent_clip agent-clip
"#
        }
        "bash" => {
            r#"_agent_clip_complete() {
  local cur="${COMP_WORDS[COMP_CWORD]}"
  local cmds="add ls show copy pull next run edit pick status wait done failed requeue restore replace archive mv-project projects stats focus remote herdr-sync mcp doctor completions"
  if [[ $COMP_CWORD -eq 1 ]]; then
    COMPREPLY=( $(compgen -W "$cmds" -- "$cur") )
  fi
}
complete -F _agent_clip_complete agent-clip
"#
        }
        "fish" => {
            r#"set -l cmds add ls show copy pull next run edit pick status wait done failed requeue restore replace archive mv-project projects stats focus remote herdr-sync mcp doctor completions
complete -c agent-clip -f -n "not __fish_seen_subcommand_from $cmds" -a "$cmds"
"#
        }
        other => usage_error(&format!("unsupported shell '{other}' (expected zsh, bash, or fish)")),
    };
    emit(script);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(action) = args.first() else {
        usage_error("the following arguments are required: action")
    };
    let rest = &args[1..];
    match action.as_str() {
        "add" => cmd_add(rest),
        "list" | "ls" => cmd_list(rest),
        "show" => cmd_show(rest),
        "copy" => cmd_copy(rest),
        "pull" => cmd_pull(rest),
        "next" => cmd_pull_mode(rest, true),
        "run" => run::cmd_run(rest),
        "edit" => run::cmd_edit(rest),
        "status" => workflow::cmd_status(rest),
        "wait" => workflow::cmd_wait(rest),
        "done" => workflow::cmd_done(rest),
        "failed" => workflow::cmd_failed(rest),
        "retry" | "requeue" => workflow::cmd_requeue(rest),
        "restore" => workflow::cmd_restore(rest),
        "replace" => workflow::cmd_replace(rest),
        "pick" => pick::cmd_pick(rest),
        "archive" => cmd_archive(rest),
        "mv-project" => cmd_mv_project(rest),
        "projects" => cmd_projects(rest),
        "stats" => cmd_stats(rest),
        "herdr-sync" => herdr::cmd_sync(rest),
        "focus" => herdr::cmd_focus(rest),
        "remote" => remote::cmd_remote(rest),
        "mcp" => mcp::cmd_mcp(rest),
        "doctor" => cmd_doctor(rest),
        "completions" => cmd_completions(rest),
        "-V" | "--version" => println!("agent-clip {VERSION}"),
        "-h" | "--help" => println!("{USAGE}"),
        other => usage_error(&format!("argument action: invalid choice: '{other}'")),
    }
    // Writers refresh herdr's sidebar counts asynchronously once the store lock is released.
    if matches!(
        action.as_str(),
        "add"
            | "copy"
            | "pull"
            | "next"
            | "edit"
            | "archive"
            | "mv-project"
            | "done"
            | "failed"
            | "retry"
            | "requeue"
            | "restore"
            | "replace"
    ) {
        herdr::trigger_sync_async();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_top_level_handles_nested_archived_and_ids() {
        let h = scan_top_level(r#"{"id":12,"display_id":4,"period":"2026-12","ts":1796100000.5,"archived":true}"#);
        assert_eq!(h.id, Some(12));
        assert_eq!(h.display_id, Some(4));
        assert_eq!(h.period.as_deref(), Some("2026-12"));
        assert_eq!(h.ts, Some(1796100000.5));
        assert_eq!(h.archived, Some(true));

        let h = scan_top_level(
            r#"{"id":12,"archived":false,"history":[{"action":"restore","archived":true,"display_id":99,"period":"1999-01"}]}"#,
        );
        assert_eq!(h.id, Some(12));
        assert_eq!(h.display_id, None);
        assert_eq!(h.period, None);
        assert_eq!(h.archived, Some(false));

        let h = scan_top_level(r#"{"id":7,"history":[{"id":99,"archived":true}],"archived":false}"#);
        assert_eq!(h.id, Some(7));
        assert_eq!(h.archived, Some(false));

        let h = scan_top_level(r#"{"id":3,"cmd":"echo \"archived\":true","archived":false}"#);
        assert_eq!(h.id, Some(3));
        assert_eq!(h.archived, Some(false));

        assert_eq!(scan_top_level(r#"{"id":1,"archived":true"#), ScannedHeader::default());
        assert_eq!(scan_top_level("not json"), ScannedHeader::default());

        let h = scan_top_level(r#"{"id":5,"machine":"mini","display_id":2,"archived":true}"#);
        assert!(h.remote);
        assert_eq!((h.id, h.display_id, h.archived), (Some(5), Some(2), Some(true)));
        for own in [
            r#"{"id":5,"machine":null}"#,
            r#"{"id":5,"machine":""}"#,
            r#"{"peer":{"machine":"x"}}"#,
        ] {
            assert!(!scan_top_level(own).remote, "{own}");
        }
    }

    #[test]
    fn references_name_a_machine_without_shadowing_months() {
        let machine = |name: &str, period: Option<&str>, n| ClipRef::Machine(name.into(), period.map(String::from), n);
        assert_eq!(
            ClipRef::parse("cfe-mac-mini#12"),
            Some(machine("cfe-mac-mini", None, 12))
        );
        assert_eq!(
            ClipRef::parse("mini#2611-12"),
            Some(machine("mini", Some("2026-11"), 12))
        );
        assert_eq!(
            ClipRef::parse("2026-11#12"),
            Some(ClipRef::PeriodDisplay("2026-11".into(), 12))
        );
        assert_eq!(
            ClipRef::parse("2611-12"),
            Some(ClipRef::PeriodDisplay("2026-11".into(), 12))
        );
        assert_eq!(ClipRef::parse("#12"), Some(ClipRef::DisplayOrCanonical(12)));
        for bad in ["mini#", "mini#@4", "mini#a#4", "mini"] {
            assert_eq!(ClipRef::parse(bad), None, "{bad}");
        }
        assert_eq!(machine_label(Some("mini"), "#12".into()), "mini#12");
        assert_eq!(machine_label(Some("mini"), "2611-12".into()), "mini#2611-12");
    }

    #[test]
    fn legacy_month_numbers_respect_local_boundaries_and_explicit_overrides() {
        for period in ["2024-02", "2026-03", "2026-11", "2026-12", "2027-01"] {
            let (start, end) = local_month_bounds(period).expect("local calendar month");
            let entry = |id, ts, month: Option<&str>| Entry {
                raw: String::new(),
                id: Some(id),
                display_id: None,
                period: month.map(String::from),
                ts: Some(ts),
                remote: false,
                clip: None,
            };
            let mut store = Store {
                entries: vec![entry(91, start - 0.25, None), entry(92, end, None)],
                ends_with_newline: true,
            };
            assert_eq!(store.max_display_id_for_period(period), 0);
            store.entries.push(entry(8, start, None));
            assert_eq!(store.max_display_id_for_period(period), 8);
            store.entries.push(entry(9, end - 0.25, None));
            assert_eq!(store.max_display_id_for_period(period), 9);
            store.entries.push(entry(93, start, Some("1999-12")));
            store.entries.push(entry(11, end, Some(period)));
            assert_eq!(store.max_display_id_for_period(period), 11);
        }
    }

    #[test]
    fn clip_ref_parses_display_period_and_canonical_forms() {
        assert_eq!(ClipRef::parse("12"), Some(ClipRef::DisplayOrCanonical(12)));
        assert_eq!(ClipRef::parse("#12"), Some(ClipRef::DisplayOrCanonical(12)));
        assert_eq!(ClipRef::parse("@2055"), Some(ClipRef::Canonical(2055)));
        assert_eq!(
            ClipRef::parse("2612-55"),
            Some(ClipRef::PeriodDisplay("2026-12".into(), 55))
        );
        assert_eq!(
            ClipRef::parse("2611#55"),
            Some(ClipRef::PeriodDisplay("2026-11".into(), 55))
        );
        assert_eq!(
            ClipRef::parse("2611/55"),
            Some(ClipRef::PeriodDisplay("2026-11".into(), 55))
        );
        assert_eq!(
            ClipRef::parse("2026-11-55"),
            Some(ClipRef::PeriodDisplay("2026-11".into(), 55))
        );
        assert_eq!(
            ClipRef::parse("2026-11#55"),
            Some(ClipRef::PeriodDisplay("2026-11".into(), 55))
        );
        assert_eq!(
            ClipRef::parse("2026-11/55"),
            Some(ClipRef::PeriodDisplay("2026-11".into(), 55))
        );
        // Plain YYYY-MM (without a clip number) must not misparse as YYMM-N.
        assert_eq!(ClipRef::parse("2026-11"), None);
        assert_eq!(ClipRef::parse("nope"), None);
        assert_eq!(format_short_id(55, Some("2026-12")).as_deref(), Some("2612-55"));
    }

    #[test]
    fn project_name_handles_standard_bare_and_submodule_paths() {
        assert_eq!(
            project_name_from_common(Path::new("/tmp/dev/my-app/.git")).as_deref(),
            Some("my-app")
        );
        assert_eq!(
            project_name_from_common(Path::new("/tmp/dev/my-app.git")).as_deref(),
            Some("my-app")
        );
        assert_eq!(
            project_name_from_common(Path::new("/tmp/dev/root/.git/modules/sub-lib")).as_deref(),
            Some("sub-lib")
        );
    }

    #[test]
    fn wrap_with_cd_skips_same_dir_and_formats_multiline() {
        assert_eq!(wrap_with_cd("npm test", "/tmp", "/tmp"), "npm test");
        assert_eq!(
            wrap_with_cd("npm test", "/tmp/a b", "/tmp"),
            "cd '/tmp/a b' && npm test"
        );
        assert_eq!(
            wrap_with_cd("echo 1\necho 2", "/tmp/sub", "/tmp"),
            "cd /tmp/sub && {\necho 1\necho 2\n}"
        );
    }
}
