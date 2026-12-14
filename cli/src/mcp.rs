//! Built-in stdio Model Context Protocol (MCP) server (`agent-clip mcp`).
//!
//! Exposes structured tools (`queue_command`, `wait_for_command`, `replace_command`,
//! `get_command_status`, `list_pending`) over JSON-RPC 2.0 on stdin/stdout with zero extra
//! dependencies. Lets sandboxed agents queue commands without shell heredocs or direct
//! filesystem write access to `~/.agent-clip`.

use super::{
    add_clip_record, detect_agent, directory_identity, file_stamp, herdr, lock, now, paths, py_strip, safety,
    visible, waiters, watch, workflow, AddOptions, Store,
};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const SERVER_NAME: &str = "agent-clip";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn cmd_mcp(args: &[String]) {
    super::parse(args, &[], false).max_pos(0);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();

    while let Some((msg, content_length_framed)) = read_message(&mut reader) {
        if let Some(reply) = handle_request(&msg) {
            if write_message(&mut writer, &reply, content_length_framed).is_err() {
                break;
            }
        }
    }
}

/// Reads either newline-delimited JSON (standard MCP stdio) or LSP-style `Content-Length:` framed JSON.
fn read_message<R: BufRead>(reader: &mut R) -> Option<(Value, bool)> {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(len_str) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            let content_len: usize = len_str.trim().parse().ok()?;
            // Consume remaining headers until blank line.
            loop {
                let mut hdr = String::new();
                if reader.read_line(&mut hdr).ok()? == 0 {
                    return None;
                }
                if hdr.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).ok()?;
            let val: Value = serde_json::from_slice(&body).ok()?;
            return Some((val, true));
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            return Some((val, false));
        }
    }
}

fn write_message<W: Write>(writer: &mut W, msg: &Value, content_length_framed: bool) -> io::Result<()> {
    let encoded = serde_json::to_string(msg).unwrap();
    if content_length_framed {
        write!(writer, "Content-Length: {}\r\n\r\n{}", encoded.len(), encoded)?;
    } else {
        writeln!(writer, "{encoded}")?;
    }
    writer.flush()
}

pub fn handle_request(req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no id) require no response.
    if id.is_none() {
        return None;
    }
    let id = id.unwrap();

    let result = match method {
        "initialize" => {
            let proto = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2024-11-05");
            Ok(json!({
                "protocolVersion": proto,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                }
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match call_tool(name, &arguments) {
                Ok(payload) => Ok(json!({
                    "content": [{"type": "text", "text": serde_json::to_string_pretty(&payload).unwrap()}],
                    "isError": false
                })),
                Err(msg) => Ok(json!({
                    "content": [{"type": "text", "text": msg}],
                    "isError": true
                })),
            }
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    };

    Some(match result {
        Ok(res) => json!({"jsonrpc": "2.0", "id": id, "result": res}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "queue_command",
            "description": "Queue a shell command on agent-clip for the user to review and run (logins, sudo, interactive tools, deploys, etc.).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cmd": { "type": "string", "description": "Exact shell command or multi-line script to queue." },
                    "note": { "type": "string", "description": "Short human-readable explanation of what the command does." },
                    "cwd": { "type": "string", "description": "Working directory where the command should run (defaults to server cwd)." },
                    "project": { "type": "string", "description": "Optional project name override (auto-detected from git repo)." },
                    "group": { "type": "string", "description": "Optional ordered group name for sequential steps." },
                    "agent": { "type": "string", "description": "Optional originating agent name." },
                    "ephemeral": { "type": "boolean", "description": "If true, redact the command after completion." },
                    "ttl": { "type": "string", "description": "Optional expiry duration (e.g. '5m', '1h') after which the command is redacted." }
                },
                "required": ["cmd"]
            }
        },
        {
            "name": "wait_for_command",
            "description": "Wait (event-driven via kqueue) for a queued command to succeed, fail, or be archived, and display a live waiting badge in the UI.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Clip ID returned by queue_command." },
                    "timeout_seconds": { "type": "number", "description": "Max seconds to wait (default 30)." },
                    "agent": { "type": "string", "description": "Optional agent label shown in the waiting badge." }
                },
                "required": ["id"]
            }
        },
        {
            "name": "replace_command",
            "description": "Replace a clip's command (keeping the same ID and group, preserving the previous revision in history).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Clip ID to replace." },
                    "cmd": { "type": "string", "description": "Replacement command text." },
                    "note": { "type": "string", "description": "Optional updated note." }
                },
                "required": ["id", "cmd"]
            }
        },
        {
            "name": "get_command_status",
            "description": "Inspect the current state, exit code, output tail, history, and waiter state of a clip.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Clip ID to inspect." }
                },
                "required": ["id"]
            }
        },
        {
            "name": "list_pending",
            "description": "List active or queued clips, optionally filtered by project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Optional project filter." },
                    "include_archived": { "type": "boolean", "description": "Include archived clips (default false)." },
                    "limit": { "type": "integer", "description": "Max clips to return (default 30)." }
                }
            }
        }
    ])
}

fn call_tool(name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "queue_command" => tool_queue_command(args),
        "wait_for_command" => tool_wait_for_command(args),
        "replace_command" => tool_replace_command(args),
        "get_command_status" => tool_get_status(args),
        "list_pending" => tool_list_pending(args),
        other => Err(format!("unknown tool: {other}")),
    }
}

fn tool_queue_command(args: &Value) -> Result<Value, String> {
    let raw_cmd = args
        .get("cmd")
        .and_then(Value::as_str)
        .ok_or("missing required string field 'cmd'")?;
    let cmd = raw_cmd.trim_matches('\n');
    if py_strip(cmd).is_empty() {
        return Err("empty command".into());
    }
    let cwd = match args.get("cwd").and_then(Value::as_str) {
        Some(d) if !d.is_empty() => PathBuf::from(directory_identity(std::path::Path::new(d))),
        _ => PathBuf::from(directory_identity(&std::env::current_dir().unwrap_or_default())),
    };
    let group = args
        .get("group")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let expires_at = match args.get("ttl").and_then(Value::as_str) {
        Some(spec) if !spec.is_empty() => Some(now() + safety::parse_duration_secs(spec)?),
        _ => None,
    };
    let opts = AddOptions {
        cmd: cmd.to_string(),
        note: args.get("note").and_then(Value::as_str).unwrap_or("").to_string(),
        project: args
            .get("project")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from),
        cwd,
        agent: args
            .get("agent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from),
        group,
        ephemeral: args.get("ephemeral").and_then(Value::as_bool).unwrap_or(false),
        expires_at,
    };
    let added = add_clip_record(opts)?;
    herdr::trigger_sync_async();
    Ok(json!({
        "id": added.id,
        "display_id": added.display_id,
        "period": added.period,
        "short_id": super::format_short_id(added.display_id, Some(&added.period)),
        "project": added.project,
        "status": "queued",
        "already_queued": added.already_queued,
        "safety": added.safety.to_json(),
    }))
}

fn tool_wait_for_command(args: &Value) -> Result<Value, String> {
    let id = args
        .get("id")
        .and_then(Value::as_i64)
        .ok_or("missing required integer field 'id'")?;
    let timeout_secs = args
        .get("timeout_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(30.0);
    if !timeout_secs.is_finite() || timeout_secs < 0.0 {
        return Err("timeout_seconds must be a finite, nonnegative number".into());
    }
    let timeout = Duration::try_from_secs_f64(timeout_secs).map_err(|_| "invalid timeout_seconds")?;
    let agent = args
        .get("agent")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| detect_agent());

    let p = paths();
    let _waiter = waiters::WaiterGuard::register(&p.dir, id, agent, timeout_secs);
    let started = Instant::now();
    let mut watcher = watch::StoreWatch::new(&p.dir, &p.store).ok();
    let mut last_stamp = None;
    let mut first = true;

    loop {
        let stamp = file_stamp(&p.store);
        if first || stamp != last_stamp {
            first = false;
            last_stamp = stamp;
            let s = Store::try_load_for_canonical_id(&p, id)?;
            let i = s
                .find_canonical(id)
                .ok_or_else(|| format!("no clip with id {id}"))?;
            let c = s.clip(i);
            if c.archived() || matches!(c.state(), "succeeded" | "failed") {
                let mut val = s.value(i);
                val["status"] = json!(c.state());
                val["archived"] = json!(c.archived());
                if val.get("display_id").is_none() {
                    val["display_id"] = json!(c.display_id());
                }
                if val.get("period").is_none() {
                    if let Some(period) = c.period() {
                        val["period"] = json!(period);
                    }
                }
                val["timed_out"] = json!(false);
                return Ok(val);
            }
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            let s = Store::try_load_for_canonical_id(&p, id)?;
            let i = s
                .find_canonical(id)
                .ok_or_else(|| format!("no clip with id {id}"))?;
            let c = s.clip(i);
            let mut val = s.value(i);
            val["status"] = json!(c.state());
            val["archived"] = json!(c.archived());
            if val.get("display_id").is_none() {
                val["display_id"] = json!(c.display_id());
            }
            if val.get("period").is_none() {
                if let Some(period) = c.period() {
                    val["period"] = json!(period);
                }
            }
            val["timed_out"] = json!(true);
            return Ok(val);
        }
        match watcher.as_mut() {
            Some(w) => {
                if w.wait(Some(remaining)).is_err() {
                    std::thread::sleep(remaining.min(Duration::from_millis(250)));
                }
            }
            None => std::thread::sleep(remaining.min(Duration::from_millis(250))),
        }
    }
}

fn tool_replace_command(args: &Value) -> Result<Value, String> {
    let id = args
        .get("id")
        .and_then(Value::as_i64)
        .ok_or("missing required integer field 'id'")?;
    let raw_cmd = args
        .get("cmd")
        .and_then(Value::as_str)
        .ok_or("missing required string field 'cmd'")?;
    let cmd = raw_cmd.trim_matches('\n');
    if py_strip(cmd).is_empty() {
        return Err("empty command".into());
    }
    let note = args.get("note").and_then(Value::as_str);
    let p = paths();
    let _lock = lock(&p);
    let mut s = Store::try_load_for_canonical_id(&p, id)?;
    let i = s
        .find_canonical(id)
        .ok_or_else(|| format!("no clip with id {id}"))?;
    workflow::replace_clip(&mut s, i, cmd, note);
    s.try_save(&p)?;
    herdr::trigger_sync_async();
    let c = s.clip(i);
    Ok(json!({
        "id": id,
        "display_id": c.display_id(),
        "period": c.period(),
        "short_id": c.short_id(),
        "status": "queued",
        "safety": safety::analyze(cmd).to_json()
    }))
}

fn tool_get_status(args: &Value) -> Result<Value, String> {
    let id = args
        .get("id")
        .and_then(Value::as_i64)
        .ok_or("missing required integer field 'id'")?;
    let p = paths();
    let s = Store::try_load_for_canonical_id(&p, id)?;
    let i = s
        .find_canonical(id)
        .ok_or_else(|| format!("no clip with id {id}"))?;
    let c = s.clip(i);
    let mut val = s.value(i);
    val["status"] = json!(c.state());
    val["archived"] = json!(c.archived());
    if val.get("display_id").is_none() {
        val["display_id"] = json!(c.display_id());
    }
    if val.get("period").is_none() {
        if let Some(period) = c.period() {
            val["period"] = json!(period);
        }
    }
    if let Some(short) = c.short_id() {
        val["short_id"] = json!(short);
    }
    if let Some(w) = waiters::active_waiters(&p.dir).get(&id) {
        val["waiting_agent"] = json!(w.agent);
        val["waiting_deadline"] = json!(w.deadline_at);
    }
    Ok(val)
}

fn tool_list_pending(args: &Value) -> Result<Value, String> {
    let p = paths();
    let include_archived = args.get("include_archived").and_then(Value::as_bool).unwrap_or(false);
    let project = args.get("project").and_then(Value::as_str).filter(|s| !s.is_empty());
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(30) as usize;
    let s = if include_archived {
        Store::try_load(&p)?
    } else {
        Store::try_load_active(&p)?
    };
    let shown = visible(&s, include_archived, project);
    let start = shown.len().saturating_sub(limit);
    let active_waiters = waiters::active_waiters(&p.dir);
    let clips: Vec<Value> = shown[start..]
        .iter()
        .map(|&(i, c)| {
            let mut v = s.value(i);
            v["status"] = json!(c.state());
            v["archived"] = json!(c.archived());
            if v.get("display_id").is_none() {
                v["display_id"] = json!(c.display_id());
            }
            if v.get("period").is_none() {
                if let Some(period) = c.period() {
                    v["period"] = json!(period);
                }
            }
            if let Some(short) = c.short_id() {
                v["short_id"] = json!(short);
            }
            if let Some(w) = active_waiters.get(&c.id()) {
                v["waiting_agent"] = json!(w.agent);
            }
            v
        })
        .collect();
    Ok(json!({ "clips": clips, "count": clips.len() }))
}
