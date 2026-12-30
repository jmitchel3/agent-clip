//! Clips queued on other machines, mirrored into the local store.
//!
//! The machine an agent runs on owns its clips. This side pulls them over Herdr's machine
//! connection (`hc exec --on NAME`) or ssh, and stores each one as an ordinary row with a
//! `machine` name and a `peer` record of what was last synced. Every local client can then copy,
//! complete or archive it like any other clip. A row whose `updated_at` has moved past its `peer`
//! record holds a local edit, which is sent back so an agent waiting on the other machine wakes up.
//!
//! `export` and `apply` run on the owning machine. Neither ever touches mirrored rows, so two
//! machines can follow each other without echoing clips back and forth.

use super::{
    die, emit, file_stamp, herdr, now, parse, parse_period_prefix, paths, sh_quote, try_lock, usage_error, waiters,
    watch, workflow, Paths, Store, VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

const PROTOCOL: u64 = 1;
/// How long an idle request stays open on the other machine before it is renewed.
const POLL: Duration = Duration::from_secs(110);
const CALL: Duration = Duration::from_secs(20);
/// Herdr keeps the first 8 MB of output. Larger stores arrive over several requests.
const PAGE_BYTES: usize = 4 << 20;
/// Re-read this much before the newest known change, so a clock step can't hide an update.
const OVERLAP_SECS: f64 = 60.0;
const MAX_BACKOFF: Duration = Duration::from_secs(60);

const ATTEMPT_FIELDS: [&str; 7] = [
    "status",
    "exit_code",
    "completed_at",
    "duration_ms",
    "output_tail",
    "user_note",
    "edited",
];
const COMMAND_FIELDS: [&str; 6] = ["cmd", "note", "risk", "sensitive", "ephemeral", "expires_at"];

// MARK: - Configuration

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub name: String,
    /// ssh destination. Without one, `name` is a machine Herdr already knows (`hc machine ls`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh: Option<String>,
    /// How to start agent-clip there, when it isn't on the PATH or in ~/.local/bin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Config {
    #[serde(default)]
    machines: Vec<Machine>,
}

fn config_path(p: &Paths) -> PathBuf {
    p.dir.join("machines.json")
}

pub fn machines(p: &Paths) -> Result<Vec<Machine>, String> {
    let bytes = match fs::read(config_path(p)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read machines.json: {e}")),
    };
    let config: Config = serde_json::from_slice(&bytes).map_err(|e| format!("machines.json: {e}"))?;
    match config.machines.iter().find(|m| !valid_name(&m.name)) {
        Some(m) => Err(format!("machines.json: invalid machine name {:?}", m.name)),
        None => Ok(config.machines),
    }
}

fn save_machines(p: &Paths, machines: Vec<Machine>) -> Result<(), String> {
    let path = config_path(p);
    if machines.is_empty() {
        return match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("cannot update machines.json: {e}")),
            _ => Ok(()),
        };
    }
    let text = serde_json::to_string_pretty(&Config { machines }).unwrap() + "\n";
    write_atomic(&path, text.as_bytes()).map_err(|e| format!("cannot write machines.json: {e}"))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let written = file.write_all(bytes).and_then(|_| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Names appear in clip references (`mini#12`), file names and command lines.
pub fn valid_name(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && name.contains(|c: char| c.is_ascii_alphabetic())
        && parse_period_prefix(name).is_none()
}

// MARK: - Transport

/// Requests in flight, so stopping the watcher also stops their `hc` or `ssh` processes.
static RUNNING: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn stop_running() {
    for pid in RUNNING.lock().unwrap().drain(..) {
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
}

fn hc_bin() -> PathBuf {
    if let Some(bin) = std::env::var_os("AGENT_CLIP_HC_BIN").filter(|b| !b.is_empty()) {
        return bin.into();
    }
    // The menu bar app starts the watcher with launchd's bare PATH.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    [".local/bin/hc", ".local/bin/herdr-core"]
        .iter()
        .map(|bin| home.join(bin))
        .find(|bin| bin.exists())
        .unwrap_or_else(|| "hc".into())
}

impl Machine {
    fn command(&self, args: &[String], stdin: bool, timeout: Duration) -> Command {
        let script = format!(
            "PATH=\"$HOME/.local/bin:$PATH\"; exec {} \"$@\"",
            self.command.as_deref().unwrap_or("agent-clip")
        );
        let mut remote: Vec<String> = ["sh", "-c", &script, "sh", "remote"].map(String::from).into();
        remote.extend_from_slice(args);
        match &self.ssh {
            Some(target) => {
                let mut c = Command::new("/usr/bin/ssh");
                c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
                    .args(["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=2", "--"])
                    .arg(target)
                    .arg(remote.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" "));
                c
            }
            None => {
                let mut c = Command::new(hc_bin());
                c.args(["exec", "--on", &self.name, "--timeout"])
                    .arg(timeout.as_secs().to_string());
                if stdin {
                    c.arg("--stdin");
                }
                c.args(remote);
                c
            }
        }
    }

    /// Run one `agent-clip remote` command on the machine and parse its JSON reply.
    fn call(&self, args: &[String], input: Option<String>, timeout: Duration) -> Result<Value, String> {
        let mut child = self
            .command(args, input.is_some(), timeout)
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| match (&self.ssh, e.kind()) {
                (None, io::ErrorKind::NotFound) => "Herdr's hc command is not installed here; use --ssh".into(),
                _ => format!("cannot reach {}: {e}", self.name),
            })?;
        let pid = child.id();
        RUNNING.lock().unwrap().push(pid);
        if let (Some(mut pipe), Some(text)) = (child.stdin.take(), input) {
            thread::spawn(move || pipe.write_all(text.as_bytes()));
        }
        let mut stderr = child.stderr.take().unwrap();
        let errors = thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        let mut stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            let _ = tx.send(bytes);
        });
        // The far side enforces the same limit. This one covers a connection that went silent.
        let output = rx.recv_timeout(timeout + Duration::from_secs(10));
        if output.is_err() {
            let _ = child.kill();
        }
        let status = child.wait();
        RUNNING.lock().unwrap().retain(|p| *p != pid);
        let output = output.map_err(|_| format!("{} stopped responding", self.name))?;
        let status = status.map_err(|e| format!("cannot reach {}: {e}", self.name))?;
        if !status.success() {
            return Err(self.explain(status.code(), &errors.join().unwrap_or_default()));
        }
        let reply: Value =
            serde_json::from_slice(&output).map_err(|_| format!("{} sent an unreadable reply", self.name))?;
        match reply["protocol"].as_u64() {
            Some(PROTOCOL) => Ok(reply),
            _ => Err(format!(
                "agent-clip on {} speaks a different sync version; install the same release on both machines",
                self.name
            )),
        }
    }

    fn explain(&self, code: Option<i32>, stderr: &str) -> String {
        let name = &self.name;
        // `hc` reports its own failures as one JSON object.
        let failure = stderr
            .lines()
            .find_map(|line| serde_json::from_str::<Value>(line).ok())
            .map(|v| v["error"].clone())
            .filter(Value::is_object);
        if let Some(error) = failure {
            let text = |key: &str| error[key].as_str().unwrap_or("").trim().to_owned();
            return match (text("message"), text("hint")) {
                (message, hint) if hint.is_empty() => format!("{name}: {message}"),
                (message, hint) => format!("{name}: {message} ({hint})"),
            };
        }
        if stderr.contains("invalid choice: 'remote'") {
            return format!("agent-clip on {name} is too old to sync; install the same release on both machines");
        }
        if matches!(code, Some(126 | 127)) {
            return format!("agent-clip is not installed on {name}");
        }
        let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
        match last.trim() {
            "" => format!("{name}: request failed (exit {})", code.unwrap_or(-1)),
            last => format!("{name}: {last}"),
        }
    }
}

// MARK: - Owning machine: export and apply

fn changed_at(row: &Value) -> f64 {
    row["updated_at"].as_f64().or_else(|| row["ts"].as_f64()).unwrap_or(0.0)
}

fn count(v: &Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}

/// Changes whenever the store or the set of waiting agents does.
fn stamp(p: &Paths) -> String {
    let store = fs::metadata(&p.store)
        .map(|m| format!("{}.{}.{}.{}", m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
        .unwrap_or_default();
    let mut waiting: Vec<_> = waiters::active_waiters(&p.dir)
        .into_values()
        .map(|w| format!("{}@{}", w.id, w.deadline_at))
        .collect();
    waiting.sort_unstable();
    format!("{store}/{}", waiting.join(","))
}

/// One of this machine's own clips, with the same redaction every other view applies.
fn exported(s: &Store, i: usize) -> Value {
    let mut row = s.public_value(i);
    let o = row.as_object_mut().unwrap();
    o.remove("short_id");
    o.remove("link");
    o.remove("expired");
    // Only this machine can match a detached Codex thread to its terminal.
    if !s.clip(i).archived() && o.get("agent").is_some_and(|a| a == "codex") {
        let known = ["hc_terminal", "herdr_pane", "tty"].iter().any(|k| o.contains_key(*k));
        let session = o.get("session_id").and_then(Value::as_str);
        if let Some(term) = session.filter(|_| !known).and_then(herdr::codex_terminal) {
            herdr::insert_terminal(o, &term);
        }
    }
    row
}

fn number(a: &super::Args, key: &str) -> Option<f64> {
    a.val(key).map(|v| {
        v.parse()
            .ok()
            .filter(|n: &f64| n.is_finite() && *n >= 0.0)
            .unwrap_or_else(|| usage_error(&format!("--{key} must be a nonnegative number")))
    })
}

/// Wait until this machine's clips differ from `--since`, then print the ones changed `--after`.
fn cmd_export(args: &[String]) {
    let a = parse(
        args,
        &[("", "since", true), ("", "after", true), ("", "timeout", true)],
        false,
    );
    a.max_pos(0);
    let timeout = Duration::from_secs_f64(number(&a, "timeout").unwrap_or(0.0).min(3600.0));
    let after = number(&a, "after");
    let p = paths();
    let started = Instant::now();
    let mut watcher = watch::StoreWatch::new(&p.dir, &p.store)
        .and_then(|mut w| w.watch_waiters(&waiters::waiters_dir(&p.dir)).map(|_| w))
        .ok();
    let current = loop {
        let current = stamp(&p);
        let left = timeout.saturating_sub(started.elapsed());
        if a.val("since") != Some(current.as_str()) || left.is_zero() {
            break current;
        }
        match watcher.as_mut().map(|w| w.wait(Some(left))) {
            Some(Ok(_)) => {}
            _ => thread::sleep(left.min(Duration::from_millis(250))),
        }
    };
    let mut reply = json!({"protocol": PROTOCOL, "version": VERSION, "now": now(), "stamp": current, "clips": []});
    if a.val("since") != Some(current.as_str()) {
        let s = Store::load(&p);
        let mut rows: Vec<(f64, usize)> = s
            .clips()
            .filter(|(_, c)| c.machine().is_none())
            .map(|(i, c)| (c.updated_at.or(c.ts).unwrap_or(0.0), i))
            .filter(|&(at, i)| match after {
                Some(after) => at >= after - OVERLAP_SECS,
                None => !s.clip(i).archived(),
            })
            .collect();
        // Oldest change first, so a partial page leaves nothing behind the reader's cursor.
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut bytes = 0;
        let mut clips = Vec::new();
        for (_, i) in rows {
            let row = exported(&s, i);
            bytes += row.to_string().len();
            if bytes > PAGE_BYTES && !clips.is_empty() {
                reply["stamp"] = json!("");
                break;
            }
            clips.push(row);
        }
        reply["clips"] = clips.into();
    }
    reply["waiters"] = waiters::active_waiters(&p.dir)
        .into_values()
        .map(|w| json!({"id": w.id, "agent": w.agent, "deadline_at": w.deadline_at}))
        .collect();
    emit(&format!("{reply}\n"));
}

/// Record edits made on another machine. The reply holds each clip as it now stands here.
fn cmd_apply(args: &[String]) {
    parse(args, &[], false).max_pos(0);
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .unwrap_or_else(|e| die(&format!("cannot read stdin: {e}")));
    let request: Value = serde_json::from_str(&text).unwrap_or_else(|e| die(&format!("bad request: {e}")));
    if request["protocol"].as_u64() != Some(PROTOCOL) {
        die("this request uses a different sync version; install the same release on both machines");
    }
    let p = paths();
    let mut clips = Vec::new();
    let mut missing = Vec::new();
    {
        let _lock = super::lock(&p);
        let mut s = Store::load(&p);
        let mut changed = false;
        for change in request["changes"].as_array().into_iter().flatten() {
            let own = change["id"]
                .as_i64()
                .and_then(|id| s.find_canonical(id))
                .filter(|&i| s.clip(i).machine().is_none());
            match own {
                Some(i) => {
                    changed |= apply(&mut s, i, change);
                    clips.push(exported(&s, i));
                }
                None => missing.push(change["id"].clone()),
            }
        }
        if changed {
            s.save(&p);
        }
    }
    herdr::trigger_sync_async();
    emit(&format!(
        "{}\n",
        json!({"protocol": PROTOCOL, "now": now(), "clips": clips, "missing": missing})
    ));
}

/// The change was made against `base_revision`. A command replaced here since then wins, so a
/// result for the old text can never complete the new one.
fn apply(s: &mut Store, i: usize, change: &Value) -> bool {
    let base = change["base_revision"].as_u64().unwrap_or(0);
    let revision = change["revision"].as_u64().unwrap_or(base);
    let replaced = revision > base;
    let fields = &change["fields"];
    let bad_command = replaced
        && !fields["cmd"]
            .as_str()
            .is_some_and(|c| !c.trim().is_empty() && !c.contains('\0'));
    if s.clip(i).revision() != base || revision < base || revision > i64::MAX as u64 || bad_command {
        return false;
    }
    let done = |state: &str| matches!(state, "succeeded" | "failed");
    let here = s.clip(i).state().to_owned();
    // A result recorded here in the meantime outranks a late report that it was only copied.
    let outranked = !replaced && done(&here) && !fields["status"].as_str().is_some_and(done);
    s.modify(i, |o| {
        let mut set = |keys: &[&str]| {
            for key in keys {
                match fields.get(*key).filter(|v| !v.is_null()) {
                    Some(v) => o.insert((*key).into(), v.clone()),
                    None => o.remove(*key),
                };
            }
        };
        if fields.get("status").is_some() && !outranked {
            set(&ATTEMPT_FIELDS);
        }
        if replaced {
            set(&COMMAND_FIELDS);
            o.remove("redacted");
            o.insert("revision".into(), json!(revision));
        }
        if let Some(archived) = change["archived"].as_bool() {
            o.insert("archived".into(), json!(archived));
        }
        for key in ["copies", "history"] {
            let Some(new) = change[key].as_array().filter(|new| !new.is_empty()) else {
                continue;
            };
            match o.get_mut(key).and_then(Value::as_array_mut) {
                Some(entries) => entries.extend(new.iter().cloned()),
                None => {
                    o.insert(key.into(), json!(new));
                }
            }
        }
        if change["redacted"].as_bool() == Some(true) && !replaced {
            workflow::redact(o);
        } else if o.get("ephemeral").and_then(Value::as_bool) == Some(true) {
            workflow::redact_history(o);
        }
        // This machine's clock orders its changes, whoever made them.
        let before = o.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0);
        o.insert("updated_at".into(), json!(now().max(before)));
    });
    true
}

// MARK: - Following machine: mirrored rows

/// The local form of a clip owned by `machine`. Terminal addresses gain the prefix Herdr uses for
/// that machine. Ttys and sockets are dropped, because the same path here is a different terminal.
fn mirrored(machine: &str, row: &Value, local_id: i64) -> Value {
    let mut out = row.clone();
    let o = out.as_object_mut().unwrap();
    for key in ["tty", "herdr_pane", "herdr_socket", "peer"] {
        o.remove(key);
    }
    for key in ["hc_terminal", "hc_space", "hc_tab"] {
        if let Some(address) = o.get(key).and_then(Value::as_str).map(|a| format!("{machine}/{a}")) {
            o.insert(key.into(), address.into());
        }
    }
    o.insert("id".into(), json!(local_id));
    o.insert("machine".into(), json!(machine));
    o.insert("peer".into(), synced_state(row, &row["id"], &row["updated_at"]));
    out
}

fn synced_state(row: &Value, remote_id: &Value, updated_at: &Value) -> Value {
    json!({
        "id": remote_id,
        "revision": row["revision"].as_u64().unwrap_or(0),
        "status": row["status"],
        "archived": row["archived"].as_bool().unwrap_or(false),
        "updated_at": updated_at,
        "copies": count(&row["copies"]),
        "history": count(&row["history"]),
    })
}

/// A local client edited this mirrored row since it was last synced.
fn edited(row: &Value) -> bool {
    row["peer"].is_object() && row["updated_at"].as_f64() != row["peer"]["updated_at"].as_f64()
}

fn mirrored_rows(s: &Store, machine: &str) -> Vec<(usize, Value)> {
    s.clips()
        .filter(|(_, c)| c.machine() == Some(machine))
        .map(|(i, _)| (i, s.value(i)))
        .filter(|(_, v)| v["peer"]["id"].is_i64())
        .collect()
}

/// What the owner needs to repeat a local edit, relative to the state both sides last shared.
fn outgoing(row: &Value) -> Value {
    let peer = &row["peer"];
    let base = peer["revision"].as_u64().unwrap_or(0);
    let revision = row["revision"].as_u64().unwrap_or(0);
    let since = |key: &str| -> Vec<Value> {
        let skip = peer[key].as_u64().unwrap_or(0) as usize;
        row[key].as_array().into_iter().flatten().skip(skip).cloned().collect()
    };
    let history = since("history");
    let recorded = history
        .iter()
        .any(|e| matches!(e["action"].as_str(), Some("succeeded" | "failed")));
    let mut fields = Map::new();
    let mut take = |keys: &[&str]| {
        for key in keys {
            fields.insert((*key).into(), row[*key].clone());
        }
    };
    if revision != base || row["status"] != peer["status"] || recorded {
        take(&ATTEMPT_FIELDS);
    }
    if revision != base {
        take(&COMMAND_FIELDS);
    }
    let mut change = json!({
        "id": peer["id"],
        "base_revision": base,
        "revision": revision,
        "fields": fields,
        "copies": since("copies"),
        "history": history,
        "redacted": row["redacted"].as_bool().unwrap_or(false),
    });
    if revision != base || row["archived"].as_bool().unwrap_or(false) != peer["archived"].as_bool().unwrap_or(false) {
        change["archived"] = json!(row["archived"].as_bool().unwrap_or(false));
    }
    change
}

/// Rows just sent to their owner, by remote ID, as they looked when they were sent.
type Sent = HashMap<i64, Value>;

/// Store rows received from `machine`. Returns how many clips were new.
fn import(p: &Paths, machine: &str, rows: &[Value], missing: &[Value], sent: &Sent) -> Result<usize, String> {
    if rows.is_empty() && missing.is_empty() {
        return Ok(0);
    }
    let _lock = try_lock(p)?;
    let mut s = Store::try_load(p)?;
    let known: HashMap<i64, usize> = mirrored_rows(&s, machine)
        .into_iter()
        .map(|(i, v)| (v["peer"]["id"].as_i64().unwrap(), i))
        .collect();
    let mut rows: Vec<&Value> = rows
        .iter()
        .filter(|r| r["id"].is_i64() && r["cmd"].is_string())
        .collect();
    // Local IDs must follow the owner's order, which is what sequences the steps of a group.
    rows.sort_by_key(|r| r["id"].as_i64());
    let mut next_id = s.max_id();
    let (mut added, mut changed) = (0, false);
    for row in rows {
        let remote_id = row["id"].as_i64().unwrap();
        let Some(&i) = known.get(&remote_id) else {
            if row["archived"].as_bool() != Some(true) {
                next_id = next_id.checked_add(1).ok_or("clip ID limit reached")?;
                s.push(&mirrored(machine, row, next_id));
                added += 1;
            }
            continue;
        };
        let local = s.value(i);
        let mut next = mirrored(machine, row, s.clip(i).id());
        match sent.get(&remote_id) {
            // Edited again while the last edit was in flight. Keep it, and send the rest next.
            Some(before)
                if before["updated_at"] != local["updated_at"]
                    && ["revision", "cmd"].iter().all(|k| before[*k] == row[*k]) =>
            {
                let shared = synced_state(before, &row["id"], &row["updated_at"]);
                next = local.clone();
                next["peer"] = shared;
            }
            Some(_) => {}
            None => {
                let stale = changed_at(row) < local["peer"]["updated_at"].as_f64().unwrap_or(0.0);
                let replaced = row["revision"].as_u64() > local["peer"]["revision"].as_u64();
                if stale || (edited(&local) && !replaced) {
                    continue;
                }
            }
        }
        if next != local {
            s.replace_value(i, &next);
            changed = true;
        }
    }
    for i in missing.iter().filter_map(|id| known.get(&id.as_i64()?)) {
        detach(&mut s, *i);
        changed = true;
    }
    if changed || added > 0 {
        s.try_save(p)?;
    }
    Ok(added)
}

/// Keep a mirrored clip as archived history once its owner is gone.
fn detach(s: &mut Store, i: usize) {
    workflow::archive_clip(s, i);
    s.modify(i, |o| {
        o.remove("peer");
    });
}

/// Newest change already received, on the owner's clock.
fn cursor(s: &Store, machine: &str) -> Option<f64> {
    mirrored_rows(s, machine)
        .iter()
        .map(|(_, v)| v["peer"]["updated_at"].as_f64().or(v["ts"].as_f64()).unwrap_or(0.0))
        .max_by(f64::total_cmp)
}

fn pull(p: &Paths, m: &Machine, since: Option<&str>, wait: Duration) -> Result<(Value, usize), String> {
    let mut args: Vec<String> = vec!["export".into(), "--timeout".into(), wait.as_secs().to_string()];
    if let Some(after) = cursor(&Store::try_load(p)?, &m.name) {
        args.extend(["--after".into(), after.to_string()]);
    }
    if let Some(since) = since.filter(|s| !s.is_empty()) {
        args.extend(["--since".into(), since.into()]);
    }
    let reply = m.call(&args, None, wait + CALL)?;
    let clips = reply["clips"].as_array().map(Vec::as_slice).unwrap_or_default();
    let added = import(p, &m.name, clips, &[], &Sent::new())?;
    Ok((reply, added))
}

/// Send local edits to their owner. Returns how many clips were sent.
fn push(p: &Paths, m: &Machine) -> Result<usize, String> {
    let sent: Sent = mirrored_rows(&Store::try_load(p)?, &m.name)
        .into_iter()
        .filter(|(_, v)| edited(v))
        .map(|(_, v)| (v["peer"]["id"].as_i64().unwrap(), v))
        .collect();
    if sent.is_empty() {
        return Ok(0);
    }
    let changes: Vec<Value> = sent.values().map(outgoing).collect();
    let request = json!({"protocol": PROTOCOL, "changes": changes}).to_string();
    let reply = m.call(&["apply".into()], Some(request), CALL)?;
    let list = |key: &str| reply[key].as_array().cloned().unwrap_or_default();
    import(p, &m.name, &list("clips"), &list("missing"), &sent)?;
    Ok(sent.len())
}

// MARK: - Watching

fn status_path(p: &Paths, name: &str) -> PathBuf {
    p.dir.join("remote").join(format!("{name}.json"))
}

/// Written only when the connection changes, so an idle or unreachable machine causes no churn.
fn set_status(p: &Paths, name: &str, error: Option<&str>) {
    let path = status_path(p, name);
    let _ = DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().unwrap());
    let _ = write_atomic(&path, json!({"at": now(), "error": error}).to_string().as_bytes());
}

fn watch_lock(p: &Paths) -> io::Result<Option<File>> {
    DirBuilder::new().recursive(true).mode(0o700).create(&p.dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(p.dir.join(".remote.lock"))?;
    let held = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0;
    Ok((!held).then_some(file))
}

/// Agents waiting on the other machine, shown here through ordinary waiter markers that belong
/// to this process. If it stops, readers see a dead process and discard them.
#[derive(Default)]
struct RemoteWaiters(HashMap<(i64, u64), waiters::WaiterGuard>);

impl RemoteWaiters {
    fn update(&mut self, p: &Paths, machine: &str, reply: &Value) {
        let skew = now() - reply["now"].as_f64().unwrap_or_else(now);
        let waiting: HashMap<(i64, u64), &Value> = reply["waiters"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| Some(((w["id"].as_i64()?, w["deadline_at"].as_f64()?.to_bits()), w)))
            .collect();
        self.0.retain(|key, _| waiting.contains_key(key));
        if waiting.keys().all(|key| self.0.contains_key(key)) {
            return;
        }
        let Ok(s) = Store::try_load(p) else { return };
        let local: HashMap<i64, i64> = mirrored_rows(&s, machine)
            .into_iter()
            .map(|(i, v)| (v["peer"]["id"].as_i64().unwrap(), s.clip(i).id()))
            .collect();
        for (key, w) in waiting {
            let left = f64::from_bits(key.1) + skew - now();
            if let (Some(&id), true, false) = (local.get(&key.0), left > 0.0, self.0.contains_key(&key)) {
                let agent = w["agent"].as_str().unwrap_or("unknown");
                if let Some(guard) = waiters::WaiterGuard::register(&p.dir, id, agent, left) {
                    self.0.insert(key, guard);
                }
            }
        }
    }
}

/// Hold a request open on the machine; it answers as soon as something changes there.
fn follow(m: &Machine, push_now: &Sender<()>) {
    let p = paths();
    let mut since: Option<String> = None;
    let mut waiting = RemoteWaiters::default();
    let mut backoff = Duration::from_secs(2);
    let mut reported: Option<Option<String>> = None;
    loop {
        let wait = if since.is_some() { POLL } else { Duration::ZERO };
        let error = match pull(&p, m, since.as_deref(), wait) {
            Ok((reply, _)) => {
                waiting.update(&p, &m.name, &reply);
                since = reply["stamp"].as_str().map(String::from);
                backoff = Duration::from_secs(2);
                None
            }
            Err(e) => {
                since = None;
                Some(e)
            }
        };
        if reported.as_ref() != Some(&error) {
            set_status(&p, &m.name, error.as_deref());
            if error.is_none() {
                // Edits made while the machine was unreachable can go out now.
                let _ = push_now.send(());
            }
            reported = Some(error.clone());
        }
        if error.is_some() {
            thread::sleep(backoff);
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
}

fn send_edits(m: &Machine, wake: &Receiver<()>) {
    let p = paths();
    let mut backoff = Duration::from_secs(1);
    let mut failed = false;
    loop {
        let woke = if failed {
            wake.recv_timeout(backoff)
        } else {
            wake.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        if woke == Err(RecvTimeoutError::Disconnected) {
            return;
        }
        while wake.try_recv().is_ok() {}
        failed = push(&p, m).is_err();
        backoff = if failed {
            (backoff * 2).min(MAX_BACKOFF)
        } else {
            Duration::from_secs(1)
        };
    }
}

fn stop(code: i32) -> ! {
    stop_running();
    exit(code)
}

/// Runs until the machine list changes; the menu bar app then starts it again.
fn cmd_watch(args: &[String]) {
    let a = parse(args, &[("", "attached", false)], false);
    a.max_pos(0);
    let p = paths();
    let list = machines(&p).unwrap_or_else(|e| die(&e));
    if list.is_empty() {
        die("no machines to follow; add one with: agent-clip remote add NAME");
    }
    let _lock = match watch_lock(&p) {
        Ok(Some(lock)) => lock,
        Ok(None) => die("another process is already syncing these machines"),
        Err(e) => die(&format!("cannot lock the store directory: {e}")),
    };
    if a.flag("attached") {
        // The app holds the other end of stdin. End of file means that it quit.
        thread::spawn(move || {
            let _ = io::copy(&mut io::stdin(), &mut io::sink());
            stop(0)
        });
    }
    let mut watcher = watch::StoreWatch::new(&p.dir, &p.store)
        .unwrap_or_else(|e| die(&format!("cannot watch the store directory: {e}")));
    let senders: Vec<Sender<()>> = list
        .iter()
        .map(|m| {
            let (tx, rx) = channel();
            let (follower, pusher, wake) = (m.clone(), m.clone(), tx.clone());
            thread::spawn(move || follow(&follower, &wake));
            thread::spawn(move || send_edits(&pusher, &rx));
            tx
        })
        .collect();
    let mut seen = None;
    loop {
        if machines(&p).ok().as_ref() != Some(&list) {
            stop(0);
        }
        let current = file_stamp(&p.store);
        if seen != Some(current) {
            seen = Some(current);
            let editing: HashSet<String> = Store::try_load(&p)
                .map(|s| {
                    list.iter()
                        .filter(|m| mirrored_rows(&s, &m.name).iter().any(|(_, v)| edited(v)))
                        .map(|m| m.name.clone())
                        .collect()
                })
                .unwrap_or_default();
            for (m, tx) in list.iter().zip(&senders) {
                if editing.contains(&m.name) {
                    let _ = tx.send(());
                }
            }
        }
        if let Err(e) = watcher.wait(None) {
            eprintln!("agent-clip: cannot watch the store: {e}");
            stop(1);
        }
    }
}

// MARK: - Commands

fn cmd_add(args: &[String]) {
    let a = parse(args, &[("", "ssh", true), ("", "command", true)], false);
    a.max_pos(1);
    let Some(name) = a.pos.first() else {
        usage_error("remote add requires a machine name")
    };
    if !valid_name(name) {
        usage_error("machine names use letters, digits, '.', '_' and '-', and need at least one letter");
    }
    if a.val("ssh").is_some_and(|t| t.is_empty() || t.starts_with('-')) {
        usage_error("--ssh needs a destination such as me@host");
    }
    let machine = Machine {
        name: name.clone(),
        ssh: a.val("ssh").map(String::from),
        command: a.val("command").filter(|c| !c.trim().is_empty()).map(String::from),
    };
    let p = paths();
    let mut list = machines(&p).unwrap_or_else(|e| die(&e));
    // Prove that the connection works before saving it.
    let added = pull_all(&p, &machine).unwrap_or_else(|e| die(&e));
    list.retain(|m| m.name != machine.name);
    list.push(machine);
    save_machines(&p, list).unwrap_or_else(|e| die(&e));
    emit(&format!("following {name}: {added} new clip(s)\n"));
    if !home_app().exists() {
        emit("keep it in sync with: agent-clip remote watch\n");
    }
}

fn home_app() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Applications/Agent Clip.app")
}

/// Every page of a store too large for one reply.
fn pull_all(p: &Paths, m: &Machine) -> Result<usize, String> {
    let mut total = 0;
    loop {
        let (reply, added) = pull(p, m, None, Duration::ZERO)?;
        total += added;
        if reply["stamp"] != "" || added == 0 {
            return Ok(total);
        }
    }
}

fn cmd_rm(args: &[String]) {
    let a = parse(args, &[], false);
    a.max_pos(1);
    let Some(name) = a.pos.first() else {
        usage_error("remote rm requires a machine name")
    };
    let p = paths();
    let mut list = machines(&p).unwrap_or_else(|e| die(&e));
    let before = list.len();
    list.retain(|m| m.name != *name);
    if list.len() == before {
        die(&format!("not following a machine named {name}"));
    }
    save_machines(&p, list).unwrap_or_else(|e| die(&e));
    {
        let _lock = super::lock(&p);
        let mut s = Store::load(&p);
        let rows = mirrored_rows(&s, name);
        for (i, _) in &rows {
            detach(&mut s, *i);
        }
        if !rows.is_empty() {
            s.save(&p);
        }
    }
    let _ = fs::remove_file(status_path(&p, name));
    emit(&format!("stopped following {name}; its clips stay queued there\n"));
}

/// One line per machine: name, whether it is healthy, and a description.
pub fn overview(p: &Paths) -> Result<Vec<(String, bool, String)>, String> {
    let list = machines(p)?;
    if list.is_empty() {
        return Ok(Vec::new());
    }
    let syncing = matches!(watch_lock(p), Ok(None));
    let s = Store::try_load_active(p)?;
    Ok(list
        .into_iter()
        .map(|m| {
            let clips = s.clips().filter(|(_, c)| c.machine() == Some(&m.name)).count();
            let status: Value = fs::read(status_path(p, &m.name))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or(Value::Null);
            let (ok, text) = if !syncing {
                (
                    false,
                    "not syncing; open the Agent Clip app or run: agent-clip remote watch".into(),
                )
            } else if let Some(error) = status["error"].as_str() {
                (false, format!("not connected; {error}"))
            } else if status.is_null() {
                (true, "connecting".into())
            } else {
                (true, format!("connected, {clips} active clip(s)"))
            };
            (m.name, ok, text)
        })
        .collect())
}

fn cmd_ls(args: &[String]) {
    parse(args, &[], false).max_pos(0);
    let rows = overview(&paths()).unwrap_or_else(|e| die(&e));
    if rows.is_empty() {
        emit("not following any machines; add one with: agent-clip remote add NAME\n");
    }
    for (name, _, text) in rows {
        emit(&format!("{name}  {text}\n"));
    }
}

fn cmd_sync(args: &[String]) {
    let a = parse(args, &[], false);
    a.max_pos(1);
    let p = paths();
    let mut list = machines(&p).unwrap_or_else(|e| die(&e));
    if let Some(name) = a.pos.first() {
        list.retain(|m| m.name == *name);
    }
    if list.is_empty() {
        die("no matching machine; see: agent-clip remote ls");
    }
    let mut failed = false;
    for m in list {
        match push(&p, &m).and_then(|sent| Ok((sent, pull_all(&p, &m)?))) {
            Ok((sent, added)) => emit(&format!("{}: {added} new, {sent} sent\n", m.name)),
            Err(e) => {
                failed = true;
                eprintln!("agent-clip: {e}");
            }
        }
    }
    if failed {
        exit(1);
    }
}

pub fn cmd_remote(args: &[String]) {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("add") => cmd_add(rest),
        Some("rm") => cmd_rm(rest),
        Some("ls") | None => cmd_ls(rest),
        Some("sync") => cmd_sync(rest),
        Some("watch") => cmd_watch(rest),
        Some("export") => cmd_export(rest),
        Some("apply") => cmd_apply(rest),
        Some(other) => usage_error(&format!(
            "unknown remote command '{other}' (expected add, ls, rm, sync or watch)"
        )),
    }
}
