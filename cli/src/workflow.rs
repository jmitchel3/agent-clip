//! Completion and queue maintenance. Copies remain a delivery log; status describes the
//! current attempt, and history retains outcomes and revisions when a clip is retried.

use super::{
    current_period, detect_agent, die, emit, file_stamp, lock, now, parse, paths, safety, usage_error, waiters, watch,
    Args, Store,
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

pub fn bump_revision(o: &mut Map<String, Value>) {
    let revision = o.get("revision").and_then(Value::as_u64).unwrap_or(0);
    o.insert("revision".into(), json!(revision.saturating_add(1)));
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

pub fn set_outcome(s: &mut Store, i: usize, code: i64) -> bool {
    set_outcome_with_details(s, i, code, OutcomeDetails::default())
}

pub fn set_outcome_with_details(s: &mut Store, i: usize, code: i64, details: OutcomeDetails) -> bool {
    let outcome = if code == 0 { "succeeded" } else { "failed" };
    let old = s.value(i);
    let has_extra = details.duration_ms.is_some()
        || details.output_tail.is_some()
        || details.user_note.is_some()
        || details.edited;
    if !has_extra
        && s.clip(i).state() == outcome
        && old.get("exit_code").and_then(Value::as_i64) == Some(code)
    {
        return false;
    }
    s.modify(i, |o| {
        let at = now();
        let mut entry = json!({"ts": at, "action": outcome, "from": state(o), "to": outcome, "exit_code": code});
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
            o.insert("cmd".into(), json!("[redacted]"));
            o.insert("redacted".into(), json!(true));
        }
    });
    true
}

pub fn replace_clip(s: &mut Store, i: usize, cmd: &str, note: Option<&str>) {
    let report = safety::analyze(cmd);
    s.modify(i, |o| {
        let at = now();
        let revision = json!({
            "ts": at, "action": "replace", "from": state(o), "to": "queued",
            "cmd": o.get("cmd").cloned().unwrap_or(Value::Null),
            "note": o.get("note").cloned().unwrap_or(Value::Null),
            "archived": o.get("archived").cloned().unwrap_or(json!(false)),
            "exit_code": o.get("exit_code").cloned().unwrap_or(Value::Null),
            "completed_at": o.get("completed_at").cloned().unwrap_or(Value::Null)
        });
        append_event(o, revision);
        bump_revision(o);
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
        o.remove("exit_code");
        o.remove("completed_at");
        o.remove("duration_ms");
        o.remove("output_tail");
        o.remove("redacted");
    });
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

pub fn requeue_clip(s: &mut Store, i: usize) -> bool {
    if s.clip(i).pending() && !s.clip(i).archived() {
        return false;
    }
    s.modify(i, |o| {
        let at = now();
        let entry = json!({
            "ts": at,
            "action": "requeue",
            "from": state(o),
            "to": "queued",
            "archived": o.get("archived").cloned().unwrap_or(json!(false)),
            "exit_code": o.get("exit_code").cloned().unwrap_or(Value::Null),
            "completed_at": o.get("completed_at").cloned().unwrap_or(Value::Null)
        });
        append_event(o, entry);
        bump_revision(o);
        o.insert("archived".into(), json!(false));
        o.insert("status".into(), json!("queued"));
        o.insert("updated_at".into(), json!(at));
        o.remove("exit_code");
        o.remove("completed_at");
    });
    true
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
        let mut value = s.value(i);
        value["status"] = json!(c.state());
        value["archived"] = json!(c.archived());
        if value.get("display_id").is_none() {
            value["display_id"] = json!(c.display_id());
        }
        if value.get("period").is_none() {
            if let Some(period) = c.period() {
                value["period"] = json!(period);
            }
        }
        if let Some(short) = c.short_id() {
            value["short_id"] = json!(short);
        }
        emit(&format!("{}\n", serde_json::to_string_pretty(&value).unwrap()));
    } else {
        let archived = if c.archived() { " (archived)" } else { "" };
        emit(&format!("{} {}{archived}\n", c.label_with_short(), c.state()));
    }
}

pub fn cmd_status(args: &[String]) {
    let a = parse(args, &[("", "json", false)], false);
    let id = required_id(&a);
    let s = Store::load_for_ids(&paths(), &[id]);
    print_status(&s, s.find(id), a.flag("json"));
}

/// Event-driven wait via macOS kqueue; never acquires the writer lock so humans are never blocked.
pub fn cmd_wait(args: &[String]) {
    let a = parse(args, &[("", "timeout", true), ("", "json", false), ("", "agent", true)], false);
    let id = required_id(&a);
    let seconds: f64 = a
        .val("timeout")
        .unwrap_or("30")
        .parse()
        .unwrap_or_else(|_| usage_error("--timeout must be a finite, nonnegative number of seconds"));
    let timeout = Duration::try_from_secs_f64(seconds)
        .unwrap_or_else(|_| usage_error("--timeout must be a finite, nonnegative number of seconds"));
    let p = paths();
    let agent = a
        .val("agent")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| detect_agent());
    let (canonical_id, display_label) = {
        let s = Store::load_for_ids(&p, &[id]);
        let i = s.find(id);
        let c = s.clip(i);
        let cur_period = current_period();
        (c.id(), c.label(&cur_period))
    };
    let _waiter = waiters::WaiterGuard::register(&p.dir, canonical_id, agent, seconds);
    let started = Instant::now();
    let mut watcher = watch::StoreWatch::new(&p.dir, &p.store).ok();
    let mut last_stamp = None;
    let mut first = true;
    loop {
        let stamp = file_stamp(&p.store);
        if first || stamp != last_stamp {
            first = false;
            last_stamp = stamp;
            let s = Store::load_for_canonical_id(&p, canonical_id);
            let i = s
                .find_canonical(canonical_id)
                .unwrap_or_else(|| die(&format!("no clip with id {id}")));
            let c = s.clip(i);
            if c.archived() || c.state() == "failed" {
                print_status(&s, i, a.flag("json"));
                drop(_waiter);
                exit(1);
            }
            if c.state() == "succeeded" {
                print_status(&s, i, a.flag("json"));
                return;
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                print_status(&s, i, a.flag("json"));
                eprintln!("agent-clip: timed out waiting for {display_label}");
                drop(_waiter);
                exit(124);
            }
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            let s = Store::load_for_canonical_id(&p, canonical_id);
            let i = s
                .find_canonical(canonical_id)
                .unwrap_or_else(|| die(&format!("no clip with id {id}")));
            print_status(&s, i, a.flag("json"));
            eprintln!("agent-clip: timed out waiting for {display_label}");
            drop(_waiter);
            exit(124);
        }
        match watcher.as_mut() {
            Some(w) => {
                if w.wait(Some(remaining)).is_err() {
                    thread::sleep(remaining.min(Duration::from_millis(250)));
                }
            }
            None => thread::sleep(remaining.min(Duration::from_millis(250))),
        }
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
    let mut s = Store::load_for_ids(&p, &[id]);
    let i = s.find(id);
    if expected.is_some_and(|revision| revision != s.clip(i).revision()) {
        die("clip changed since it was loaded; this result was not recorded");
    }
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
    let mut count = 0;
    for i in targets {
        let changed = if requeue {
            requeue_clip(&mut s, i)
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
    if super::py_strip(cmd).is_empty() {
        die("empty command");
    }
    let p = paths();
    let _lock = lock(&p);
    let mut s = Store::load_for_ids(&p, &[id]);
    let i = s.find(id);
    replace_clip(&mut s, i, cmd, a.val("note"));
    s.save(&p);
    let cur_period = current_period();
    emit(&format!("replaced {}\n", s.clip(i).label(&cur_period)));
}
