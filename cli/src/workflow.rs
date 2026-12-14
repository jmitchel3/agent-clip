//! Completion and queue maintenance. Copies remain a delivery log; status describes the
//! current attempt, and history retains outcomes and revisions when a clip is retried.

use super::{
    current_period, detect_agent, die, emit, file_stamp, lock, now, parse, paths, safety, usage_error, waiters, watch,
    Args, ReviewKey, Store,
};
use serde_json::{json, Map, Value};
use std::io::{self, IsTerminal, Read};
use std::process::exit;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default, Clone)]
pub struct OutcomeDetails {
    pub duration_ms: Option<u64>,
    pub output_tail: Option<String>,
    pub user_note: Option<String>,
    pub edited: bool,
}

/// Append without discarding history written by an older or external client, even if it
/// was not an array. The rest of the clip's unknown fields remain untouched.
fn append_event(o: &mut Map<String, Value>, entry: Value) {
    let history = o.entry("history").or_insert_with(|| json!([]));
    if let Some(entries) = history.as_array_mut() {
        entries.push(entry);
    } else {
        let previous = history.take();
        *history = json!([previous, entry]);
    }
}

pub fn event(o: &mut Map<String, Value>, action: &str) {
    append_event(o, json!({"ts": now(), "action": action}));
}

pub fn event_transition(o: &mut Map<String, Value>, action: &str, from: &str, to: &str, ts: f64) {
    append_event(o, json!({"ts": ts, "action": action, "from": from, "to": to}));
}

// Swift reads revisions as Int. Never issue a token it cannot represent, or
// let an old review match a new command by saturating the counter.
fn next_revision(s: &Store, i: usize) -> Result<u64, &'static str> {
    let current = s.clip(i).revision();
    if current >= i64::MAX as u64 {
        return Err("clip has reached its revision limit");
    }
    Ok(current + 1)
}

fn required_id(a: &Args) -> &str {
    a.max_pos(1);
    a.pos
        .first()
        .map(String::as_str)
        .unwrap_or_else(|| usage_error("a clip ID is required"))
}

fn state(o: &Map<String, Value>) -> &str {
    o.get("status").and_then(Value::as_str).unwrap_or_else(|| {
        if o.get("copies")
            .and_then(Value::as_array)
            .is_some_and(|copies| !copies.is_empty())
        {
            "copied"
        } else {
            "queued"
        }
    })
}

fn clear_attempt(o: &mut Map<String, Value>, mut previous: Option<&mut Value>) {
    for key in [
        "exit_code",
        "completed_at",
        "duration_ms",
        "output_tail",
        "user_note",
        "edited",
    ] {
        if let Some(value) = o.remove(key) {
            if let Some(ref mut entry) = previous {
                entry[key] = value;
            }
        }
    }
}

fn redact_fields(o: &mut Map<String, Value>) {
    if o.contains_key("cmd") {
        o.insert("cmd".into(), json!("[redacted]"));
    }
    for key in ["output_tail", "note", "user_note"] {
        o.remove(key);
    }
}

pub fn redact_history(o: &mut Map<String, Value>) {
    fn scrub(v: &mut Value) {
        match v {
            Value::Array(entries) => entries.iter_mut().for_each(scrub),
            Value::Object(obj) => {
                redact_fields(obj);
                obj.values_mut().for_each(scrub);
            }
            _ => {}
        }
    }
    if let Some(history) = o.get_mut("history") {
        scrub(history);
    }
}

pub fn redact(o: &mut Map<String, Value>) {
    redact_fields(o);
    redact_history(o);
    o.insert("redacted".into(), json!(true));
}

pub fn set_outcome(s: &mut Store, i: usize, code: i64) -> bool {
    set_outcome_with_details(s, i, code, OutcomeDetails::default())
}

pub fn set_outcome_with_details(s: &mut Store, i: usize, code: i64, details: OutcomeDetails) -> bool {
    let outcome = if code == 0 { "succeeded" } else { "failed" };
    let old = s.value(i);
    let has_extra =
        details.duration_ms.is_some() || details.output_tail.is_some() || details.user_note.is_some() || details.edited;
    if !has_extra && s.clip(i).state() == outcome && old.get("exit_code").and_then(Value::as_i64) == Some(code) {
        return false;
    }
    s.modify(i, |o| {
        let at = now();
        let mut entry = json!({"ts": at, "action": outcome, "from": state(o), "to": outcome, "exit_code": code});
        clear_attempt(o, None);
        if let Some(ms) = details.duration_ms {
            entry["duration_ms"] = json!(ms);
            o.insert("duration_ms".into(), json!(ms));
        }
        if details.edited {
            entry["edited"] = json!(true);
            o.insert("edited".into(), json!(true));
        }
        if let Some(note) = &details.user_note {
            entry["user_note"] = json!(note);
            o.insert("user_note".into(), json!(note));
        }
        if let Some(tail) = &details.output_tail {
            o.insert("output_tail".into(), json!(tail));
        }
        append_event(o, entry);
        o.insert("status".into(), json!(outcome));
        o.insert("exit_code".into(), json!(code));
        o.insert("completed_at".into(), json!(at));
        o.insert("updated_at".into(), json!(at));
        if o.get("ephemeral").and_then(Value::as_bool) == Some(true) {
            redact(o);
        }
    });
    true
}

pub fn replace_clip(s: &mut Store, i: usize, cmd: &str, note: Option<&str>) -> Result<(), &'static str> {
    let next = next_revision(s, i)?;
    let report = safety::analyze(cmd);
    let expired = s.clip(i).is_expired();
    let redact_old = expired || s.clip(i).redacted();
    s.modify(i, |o| {
        let at = now();
        if redact_old {
            redact(o);
        }
        if expired {
            // A replacement supplies new text. Its predecessor's deadline has elapsed.
            o.remove("expires_at");
        }
        let mut revision = json!({
            "ts": at, "action": "replace", "from": state(o), "to": "queued",
            "cmd": o.get("cmd").cloned().unwrap_or(Value::Null),
            "note": o.get("note").cloned().unwrap_or(Value::Null),
            "archived": o.get("archived").cloned().unwrap_or(json!(false)),
            "exit_code": o.get("exit_code").cloned().unwrap_or(Value::Null),
            "completed_at": o.get("completed_at").cloned().unwrap_or(Value::Null)
        });
        clear_attempt(o, Some(&mut revision));
        append_event(o, revision);
        if o.get("ephemeral").and_then(Value::as_bool) == Some(true) {
            redact_history(o);
        }
        o.insert("revision".into(), json!(next));
        o.insert("cmd".into(), json!(cmd));
        if let Some(note) = note {
            o.insert("note".into(), json!(note));
        }
        if report.risk != safety::RiskLevel::None {
            o.insert("risk".into(), json!(report.risk.as_str()));
        } else {
            o.remove("risk");
        }
        if report.sensitive {
            o.insert("sensitive".into(), json!(true));
        } else {
            o.remove("sensitive");
        }
        o.insert("status".into(), json!("queued"));
        o.insert("archived".into(), json!(false));
        o.insert("updated_at".into(), json!(at));
        o.remove("redacted");
    });
    Ok(())
}

pub fn archive_clip(s: &mut Store, i: usize) -> bool {
    if s.clip(i).archived() {
        return false;
    }
    s.modify(i, |o| {
        let at = now();
        let current = state(o).to_string();
        let entry = json!({
            "ts": at,
            "action": "archive",
            "from": current,
            "to": current,
            "archived": false,
            "exit_code": o.get("exit_code").cloned().unwrap_or(Value::Null),
            "completed_at": o.get("completed_at").cloned().unwrap_or(Value::Null)
        });
        append_event(o, entry);
        o.insert("archived".into(), Value::Bool(true));
        o.insert("updated_at".into(), json!(at));
    });
    true
}

pub fn requeue_clip(s: &mut Store, i: usize) -> Result<bool, &'static str> {
    s.clip(i).available_command()?;
    if s.clip(i).pending() {
        return Ok(false);
    }
    let next = next_revision(s, i)?;
    s.modify(i, |o| {
        let at = now();
        let mut entry = json!({
            "ts": at,
            "action": "requeue",
            "from": state(o),
            "to": "queued",
            "archived": o.get("archived").cloned().unwrap_or(json!(false)),
            "exit_code": o.get("exit_code").cloned().unwrap_or(Value::Null),
            "completed_at": o.get("completed_at").cloned().unwrap_or(Value::Null)
        });
        clear_attempt(o, Some(&mut entry));
        append_event(o, entry);
        o.insert("revision".into(), json!(next));
        o.insert("archived".into(), json!(false));
        o.insert("status".into(), json!("queued"));
        o.insert("updated_at".into(), json!(at));
    });
    Ok(true)
}

pub fn restore_clip(s: &mut Store, i: usize) -> bool {
    if !s.clip(i).archived() {
        return false;
    }
    s.modify(i, |o| {
        let at = now();
        let current = state(o).to_string();
        let entry = json!({
            "ts": at,
            "action": "restore",
            "from": current,
            "to": current,
            "archived": o.get("archived").cloned().unwrap_or(json!(false)),
            "exit_code": o.get("exit_code").cloned().unwrap_or(Value::Null),
            "completed_at": o.get("completed_at").cloned().unwrap_or(Value::Null)
        });
        append_event(o, entry);
        o.insert("archived".into(), json!(false));
        o.insert("updated_at".into(), json!(at));
    });
    true
}

fn print_status(s: &Store, i: usize, as_json: bool) {
    let c = s.clip(i);
    if as_json {
        let value = s.public_value(i);
        emit(&format!("{}\n", serde_json::to_string_pretty(&value).unwrap()));
    } else {
        let archived = if c.archived() { " (archived)" } else { "" };
        let availability = if c.is_expired() {
            " (expired)"
        } else if c.redacted() {
            " (redacted)"
        } else {
            ""
        };
        emit(&format!(
            "{} {}{archived}{availability}\n",
            c.label_with_short(),
            c.state()
        ));
    }
}

pub fn cmd_status(args: &[String]) {
    let a = parse(args, &[("", "json", false)], false);
    let id = required_id(&a);
    let s = Store::load_for_ids(&paths(), &[id]);
    print_status(&s, s.find(id), a.flag("json"));
}

/// Bind a wait to the revision visible when the request was accepted, even if
/// an MCP worker is scheduled after a following replacement.
pub struct WaitRequest {
    pub key: ReviewKey,
    pub timeout: Duration,
    pub agent: String,
}

impl WaitRequest {
    pub fn wait(self) -> Result<(Store, usize, bool), String> {
        let p = paths();
        let started = Instant::now();
        let mut watcher = watch::StoreWatch::new(&p.dir, &p.store).ok();
        let mut marker = None;
        loop {
            let observed = file_stamp(&p.store);
            let s = Store::try_load_for_canonical_id(&p, self.key.id)?;
            let i = s.reviewed_index(self.key)?;
            let c = s.clip(i);
            if c.archived() || matches!(c.state(), "succeeded" | "failed") || c.available_command().is_err() {
                return Ok((s, i, false));
            }
            let since = Instant::now();
            let remaining = self.timeout.saturating_sub(since.duration_since(started));
            if remaining.is_zero() {
                return Ok((s, i, true));
            }
            let delay = c
                .expires_at
                .filter(|&t| t > 0.0)
                .and_then(|t| Duration::try_from_secs_f64((t - now()).max(0.0)).ok())
                .map_or(remaining, |ttl| ttl.min(remaining));
            if marker.is_none() {
                marker = waiters::WaiterGuard::register(&p.dir, self.key.id, &self.agent, remaining.as_secs_f64());
            }
            drop(s);
            while file_stamp(&p.store) == observed {
                let left = delay.saturating_sub(since.elapsed());
                if left.is_zero() {
                    break;
                }
                if let Some(w) = watcher.as_mut() {
                    if w.wait(Some(left)).is_err() {
                        watcher = None;
                    }
                } else {
                    thread::sleep(left.min(Duration::from_millis(250)));
                }
            }
        }
    }
}

pub fn cmd_wait(args: &[String]) {
    let a = parse(
        args,
        &[
            ("", "timeout", true),
            ("", "json", false),
            ("", "agent", true),
            ("", "revision", true),
        ],
        false,
    );
    let id = required_id(&a);
    let seconds: f64 = a
        .val("timeout")
        .unwrap_or("30")
        .parse()
        .unwrap_or_else(|_| usage_error("--timeout must be a finite, nonnegative number of seconds"));
    let timeout = Duration::try_from_secs_f64(seconds)
        .unwrap_or_else(|_| usage_error("--timeout must be a finite, nonnegative number of seconds"));
    let agent = a
        .val("agent")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| detect_agent())
        .to_owned();
    let mut key = {
        let s = Store::load_for_ids(&paths(), &[id]);
        s.clip(s.find(id)).review_key()
    };
    if let Some(r) = a.val("revision") {
        key.revision = r
            .parse()
            .unwrap_or_else(|_| usage_error("--revision must be a nonnegative integer"));
    }
    let (s, i, timed_out) = WaitRequest { key, agent, timeout }.wait().unwrap_or_else(|e| die(&e));
    if a.flag("json") {
        let mut value = s.public_value(i);
        value["timed_out"] = json!(timed_out);
        emit(&format!("{}\n", serde_json::to_string_pretty(&value).unwrap()));
    } else {
        print_status(&s, i, false);
    }
    if timed_out {
        eprintln!("agent-clip: timed out waiting for {}", s.clip(i).label_with_short());
        exit(124);
    }
    if s.clip(i).archived() || s.clip(i).state() != "succeeded" {
        exit(1);
    }
}

fn complete(args: &[String], failed: bool) {
    let a = parse(
        args,
        &[
            ("", "exit-code", true),
            ("", "revision", true),
            ("", "duration-ms", true),
            ("n", "note", true),
            ("", "edited", false),
        ],
        false,
    );
    let id = required_id(&a);
    let code = a.int("exit-code", i64::from(failed));
    if !(0..=255).contains(&code) || (failed && code == 0) {
        usage_error(if failed {
            "--exit-code must be between 1 and 255 for failed"
        } else {
            "--exit-code must be between 0 and 255"
        });
    }
    let expected = a.val("revision").map(|r| {
        r.parse::<u64>()
            .unwrap_or_else(|_| usage_error("--revision must be a nonnegative integer"))
    });
    let duration_ms = a.val("duration-ms").map(|d| {
        d.parse::<u64>()
            .unwrap_or_else(|_| usage_error("--duration-ms must be a nonnegative integer"))
    });
    let p = paths();
    let _lock = lock(&p);
    let mut s = Store::load_active_and_ids(&p, &[id]);
    let i = s.find(id);
    if expected.is_some_and(|revision| revision != s.clip(i).revision()) {
        die("clip changed since it was loaded; this result was not recorded");
    }
    super::require_ready(&s, i);
    let details = OutcomeDetails {
        duration_ms,
        output_tail: None,
        user_note: a.val("note").map(String::from),
        edited: a.flag("edited"),
    };
    if set_outcome_with_details(&mut s, i, code, details) {
        s.save(&p);
    }
    print_status(&s, i, false);
}

pub fn cmd_done(args: &[String]) {
    complete(args, false);
}

pub fn cmd_failed(args: &[String]) {
    complete(args, true);
}

fn maintenance(args: &[String], requeue: bool) {
    let a = parse(args, &[], false);
    if a.pos.is_empty() {
        usage_error("at least one clip ID is required");
    }
    let p = paths();
    let _lock = lock(&p);
    let id_refs: Vec<&str> = a.pos.iter().map(String::as_str).collect();
    let mut s = Store::load_for_ids(&p, &id_refs);
    // Resolve every ID before making any changes, so a typo cannot partially apply a batch.
    let mut targets: Vec<usize> = a.pos.iter().map(|id| s.find(id)).collect();
    targets.sort_unstable();
    targets.dedup();
    // Only persist after every target has been validated and updated in memory.
    let mut count = 0;
    for i in targets {
        let changed = if requeue {
            requeue_clip(&mut s, i).unwrap_or_else(|e| die(e))
        } else {
            restore_clip(&mut s, i)
        };
        if changed {
            count += 1;
        }
    }
    if count > 0 {
        s.save(&p);
    }
    let action = if requeue { "requeued" } else { "restored" };
    emit(&format!("{action} {count} clip(s)\n"));
}

pub fn cmd_requeue(args: &[String]) {
    maintenance(args, true);
}

pub fn cmd_restore(args: &[String]) {
    maintenance(args, false);
}

pub fn cmd_replace(args: &[String]) {
    let a = parse(args, &[("n", "note", true)], false);
    let id = required_id(&a);
    if io::stdin().is_terminal() {
        die("pass the replacement command via stdin (quoted heredoc)");
    }
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .unwrap_or_else(|e| die(&format!("cannot read stdin: {e}")));
    // Match add: remove heredoc boundary newlines, preserving all internal bytes and spaces.
    let cmd = text.trim_matches('\n');
    if cmd.contains('\0') {
        die("command contains a NUL byte");
    }
    if super::py_strip(cmd).is_empty() {
        die("empty command");
    }
    let p = paths();
    let _lock = lock(&p);
    let mut s = Store::load_for_ids(&p, &[id]);
    let i = s.find(id);
    replace_clip(&mut s, i, cmd, a.val("note")).unwrap_or_else(|e| die(e));
    s.save(&p);
    let cur_period = current_period();
    emit(&format!("replaced {}\n", s.clip(i).label(&cur_period)));
}
