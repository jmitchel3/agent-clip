use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::Duration;

struct Sandbox {
    root: PathBuf,
    cwd: PathBuf,
    store: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("agent-clip-workflow-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cwd = root.join("work");
        let store = root.join("store");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&store).unwrap();
        Self { root, cwd, store }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-clip"));
        cmd.args(args)
            .current_dir(cwd)
            .env("AGENT_CLIP_DIR", &self.store)
            .env("XDG_CONFIG_HOME", self.root.join("no-herdr"))
            .env("XDG_STATE_HOME", self.root.join("no-herdr"))
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("HC_TERMINAL_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn run_at(&self, cwd: &Path, args: &[&str], input: &str) -> Output {
        let mut child = self.command(cwd, args).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }

    fn run(&self, args: &[&str], input: &str) -> Output {
        self.run_at(&self.cwd, args, input)
    }

    fn out_at(&self, cwd: &Path, args: &[&str], input: &str) -> String {
        let output = self.run_at(cwd, args, input);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn out(&self, args: &[&str], input: &str) -> String {
        self.out_at(&self.cwd, args, input)
    }

    fn clips(&self) -> Vec<Value> {
        fs::read_to_string(self.store.join("clips.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn status(&self, id: &str) -> Value {
        serde_json::from_str(&self.out(&["status", id, "--json"], "")).unwrap()
    }

    fn write_store(&self, content: &str) {
        fs::write(self.store.join("clips.jsonl"), content).unwrap();
    }

    fn start_wait(&self, id: &str) -> Child {
        let mut child = self
            .command(&self.cwd, &["wait", id, "--timeout", "3", "--json"])
            .spawn()
            .unwrap();
        drop(child.stdin.take());
        child
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn delivery_outcomes_and_retry_retain_distinct_history() {
    let s = Sandbox::new("lifecycle");
    s.out(&["add", "-p", "demo"], "echo hello\n");
    assert_eq!(s.status("1")["status"], "queued");
    assert_eq!(s.out(&["pull", "1"], ""), "echo hello\n");
    let delivered = s.status("1");
    assert_eq!(delivered["status"], "inserted");
    assert_eq!(delivered["copies"].as_array().unwrap().len(), 1);
    assert!(delivered.get("exit_code").is_none());

    s.out(&["done", "1", "--exit-code", "23"], "");
    let failed = s.status("1");
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["exit_code"], 23);
    assert!(failed["completed_at"].is_number());
    let before_duplicate = failed["history"].as_array().unwrap().len();
    s.out(&["done", "1", "--exit-code", "23"], "");
    assert_eq!(s.status("1")["history"].as_array().unwrap().len(), before_duplicate);

    s.out(&["retry", "1"], "");
    let queued = s.status("1");
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["copies"].as_array().unwrap().len(), 1);
    assert!(queued.get("exit_code").is_none());
    assert!(queued.get("completed_at").is_none());
    assert!(queued["history"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| { event["action"] == "requeue" && event["from"] == "failed" && event["exit_code"] == 23 }));
    s.out(&["pull", "1"], "");
    s.out(&["done", "1"], "");
    let complete = s.status("1");
    assert_eq!(complete["status"], "succeeded");
    assert_eq!(complete["exit_code"], 0);
    assert_eq!(complete["copies"].as_array().unwrap().len(), 2);
    // Copying a completed clip for reference cannot silently begin another attempt.
    s.out(&["pull", "1"], "");
    assert_eq!(s.status("1")["status"], "succeeded");
}

#[test]
fn legacy_states_and_unknown_data_survive_mutations() {
    let s = Sandbox::new("legacy");
    let legacy = json!({"id": 1, "cmd": "echo old", "project": "demo", "copies": [1.0],
        "history": {"legacy": true}, "extension": {"nested": [1, 2, 3]}});
    s.write_store(&format!(
        "{legacy}\nnot json\n{{\"id\":2,\"cmd\":\"echo untouched\"}}\n"
    ));
    assert_eq!(s.status("1")["status"], "copied");
    assert_eq!(s.status("2")["status"], "queued");
    s.out(&["failed", "1"], "");
    s.out(&["requeue", "1"], "");
    let updated = s.status("1");
    assert_eq!(updated["extension"], legacy["extension"]);
    assert_eq!(updated["copies"], legacy["copies"]);
    assert_eq!(updated["history"][0], legacy["history"]);
    assert!(fs::read_to_string(s.store.join("clips.jsonl"))
        .unwrap()
        .contains("\nnot json\n"));
    assert_eq!(s.clips()[1], json!({"id": 2, "cmd": "echo untouched"}));
}

#[test]
fn restore_preserves_outcome_and_invalid_batches_are_atomic() {
    let s = Sandbox::new("restore");
    s.out(&["add"], "echo one");
    s.out(&["add"], "echo two");
    s.out(&["done", "1"], "");
    s.out(&["archive", "1", "2"], "");
    assert!(s.status("1")["archived"].as_bool().unwrap());
    assert!(!s.run(&["restore", "1", "999"], "").status.success());
    assert_eq!(s.status("1")["archived"], true);
    s.out(&["restore", "1", "1"], "");
    assert_eq!(s.status("1")["status"], "succeeded");
    assert_eq!(s.status("1")["archived"], false);
    assert_eq!(s.status("2")["archived"], true);
    assert!(!s.run(&["requeue", "1", "999"], "").status.success());
    assert_eq!(s.status("1")["status"], "succeeded");
    s.out(&["requeue", "1", "2"], "");
    for id in ["1", "2"] {
        assert_eq!(s.status(id)["status"], "queued");
        assert_eq!(s.status(id)["archived"], false);
    }
}

#[test]
fn replacement_keeps_prior_revision_and_exact_multiline_command() {
    let s = Sandbox::new("replace");
    s.out(&["add", "--group", "setup", "-n", "old note"], "echo old\n");
    s.out(&["pull", "1"], "");
    s.out(&["failed", "1", "--exit-code", "7"], "");
    s.out(&["archive", "1"], "");
    let replacement = "  printf '%s\\n' \"$HOME\"\ncat <<'END'\n  a; b $(literal)\nEND";
    s.out(&["replace", "1", "-n", "new note"], &format!("{replacement}\n"));
    let c = s.status("1");
    assert_eq!(c["cmd"], replacement);
    assert_eq!(s.out(&["show", "1"], ""), format!("{replacement}\n"));
    assert_eq!(c["note"], "new note");
    assert_eq!(c["group"], "setup");
    assert_eq!(c["status"], "queued");
    assert_eq!(c["archived"], false);
    assert_eq!(c["copies"].as_array().unwrap().len(), 1);
    assert!(c.get("exit_code").is_none());
    let revision = c["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "replace")
        .unwrap();
    assert_eq!(revision["cmd"], "echo old");
    assert_eq!(revision["note"], "old note");
    assert_eq!(revision["from"], "failed");
    assert_eq!(revision["exit_code"], 7);
    assert_eq!(revision["archived"], true);
    assert_eq!(s.clips().len(), 1);
    let before = fs::read(s.store.join("clips.jsonl")).unwrap();
    assert!(!s.run(&["replace", "1"], " \n\t").status.success());
    assert_eq!(fs::read(s.store.join("clips.jsonl")).unwrap(), before);
}

#[test]
fn groups_require_completion_and_archiving_skips_a_step() {
    let s = Sandbox::new("groups");
    for cmd in ["echo first", "echo second", "echo third"] {
        s.out(&["add", "--group", "setup"], cmd);
    }
    let blocked = s.run(&["pull", "2"], "");
    assert!(!blocked.status.success());
    assert_eq!(s.status("2")["status"], "queued");
    assert!(s.status("2")["copies"].as_array().unwrap().is_empty());
    assert_eq!(s.out(&["next", "--group", "setup"], ""), "echo first\n");
    assert_eq!(s.status("1")["status"], "inserted");
    assert_eq!(s.out(&["next", "--group", "setup"], ""), "echo first\n");
    s.out(&["done", "1"], "");
    assert_eq!(s.out(&["next", "--group", "setup"], ""), "echo second\n");
    s.out(&["failed", "2"], "");
    assert!(!s.run(&["pull", "3"], "").status.success());
    s.out(&["archive", "2"], "");
    assert_eq!(s.out(&["next", "--group", "setup"], ""), "echo third\n");
    s.out(&["done", "3"], "");
    assert!(!s.run(&["next", "--group", "setup"], "").status.success());
    // Restoring an unfinished earlier step reinstates it as the next step.
    s.out(&["restore", "2"], "");
    s.out(&["retry", "2"], "");
    assert_eq!(s.out(&["next", "--group", "setup"], ""), "echo second\n");
}

#[test]
fn cwd_and_group_distinguish_requests_without_splitting_project() {
    let s = Sandbox::new("cwd");
    let other = s.root.join("other");
    fs::create_dir_all(&other).unwrap();
    s.out(&["add", "-p", "same", "--group", "setup"], "echo shared");
    s.out_at(&other, &["add", "-p", "same", "--group", "setup"], "echo shared");
    s.out(&["add", "-p", "same", "--group", "another"], "echo shared");
    assert_eq!(s.clips().len(), 3);
    assert!(s
        .out(&["add", "-p", "same", "--group", "setup"], "echo shared")
        .contains("already queued"));
    assert_eq!(s.clips().len(), 3);
    // The unfinished first group in another directory must not block this directory.
    assert_eq!(
        s.out_at(&other, &["next", "-p", "same", "--cwd", ".", "--group", "setup"], ""),
        "echo shared\n"
    );
    assert_eq!(s.status("2")["status"], "inserted");
    assert_eq!(s.status("1")["status"], "queued");
}

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Agent Clip Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn worktrees_keep_repo_identity_and_default_pull_uses_exact_directory() {
    let s = Sandbox::new("worktrees");
    git(&s.cwd, &["init", "--quiet", "--initial-branch=main"]);
    git(&s.cwd, &["commit", "--quiet", "--allow-empty", "-m", "fixture"]);
    let feature = s.root.join("feature");
    git(
        &s.cwd,
        &["worktree", "add", "--quiet", "-b", "topic", feature.to_str().unwrap()],
    );
    s.out(&["add"], "echo shared");
    s.out_at(&feature, &["add"], "echo shared");
    let clips = s.clips();
    assert_eq!(clips.len(), 2);
    assert_eq!(clips[0]["project"], clips[1]["project"]);
    assert_eq!(clips[0]["repo"], clips[1]["repo"]);
    assert_ne!(clips[0]["worktree"], clips[1]["worktree"]);
    assert_eq!(clips[0]["cwd"], fs::canonicalize(&s.cwd).unwrap().to_str().unwrap());
    assert_eq!(clips[1]["cwd"], fs::canonicalize(&feature).unwrap().to_str().unwrap());
    assert_eq!(clips[0]["branch"], "main");
    assert_eq!(clips[1]["branch"], "topic");
    let picked: Value = serde_json::from_str(&s.out(&["pull", "--json"], "")).unwrap();
    assert_eq!(picked["id"], 1);
    let picked: Value = serde_json::from_str(&s.out_at(&feature, &["pull", "--json"], "")).unwrap();
    assert_eq!(picked["id"], 2);
}

#[test]
fn relative_and_symlink_cwd_are_canonicalized_for_deduplication() {
    let s = Sandbox::new("canonical");
    let target = s.cwd.join("target");
    fs::create_dir_all(&target).unwrap();
    let link = s.cwd.join("alias");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    s.out(&["add", "-p", "demo", "--cwd", "target/..//target"], "echo same");
    let duplicate = s.out(&["add", "-p", "demo", "--cwd", "alias"], "echo same");
    assert!(duplicate.contains("already queued"));
    let c = &s.clips()[0];
    assert_eq!(c["cwd"], fs::canonicalize(&target).unwrap().to_str().unwrap());
    assert_eq!(s.clips().len(), 1);
}

#[test]
fn queueing_an_old_clip_again_marks_it_active() {
    let s = Sandbox::new("requeue-old");
    s.out(&["add", "-p", "demo"], "echo same");
    s.out(&["add", "-p", "demo"], "echo same");
    assert!(s.clips()[0]["updated_at"].is_null(), "a fresh repeat needs no write");
    let mut old = s.clips()[0].clone();
    let ts = old["ts"].as_f64().unwrap();
    old["ts"] = (ts - 10.0 * 86_400.0).into();
    fs::write(s.store.join("clips.jsonl"), format!("{old}\n")).unwrap();
    assert!(s.out(&["add", "-p", "demo"], "echo same").contains("already queued"));
    let clips = s.clips();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0]["ts"], old["ts"]);
    assert!(clips[0]["updated_at"].as_f64().unwrap() >= ts);
}

#[test]
fn wait_observes_completion_without_blocking_writers() {
    let s = Sandbox::new("wait");
    s.out(&["add"], "echo wait");
    let mut waiter = s.start_wait("1");
    thread::sleep(Duration::from_millis(80));
    assert!(waiter.try_wait().unwrap().is_none());
    s.out(&["done", "1"], "");
    let result = waiter.wait_with_output().unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["status"],
        "succeeded"
    );
    s.out(&["requeue", "1"], "");
    let timeout = s.run(&["wait", "1", "--timeout", "0.02", "--json"], "");
    assert_eq!(timeout.status.code(), Some(124));
    assert_eq!(
        serde_json::from_slice::<Value>(&timeout.stdout).unwrap()["status"],
        "queued"
    );
    s.out(&["failed", "1"], "");
    assert_eq!(s.run(&["wait", "1", "--timeout", "0"], "").status.code(), Some(1));
    s.out(&["done", "1"], "");
    s.out(&["archive", "1"], "");
    assert_eq!(s.run(&["wait", "1", "--timeout", "0"], "").status.code(), Some(1));
}

#[test]
fn invalid_lifecycle_arguments_do_not_mutate_state() {
    let s = Sandbox::new("invalid");
    s.out(&["add"], "echo unchanged");
    let before = fs::read(s.store.join("clips.jsonl")).unwrap();
    for args in [
        vec!["done", "1", "--exit-code", "256"],
        vec!["done", "1", "--exit-code", "-1"],
        vec!["failed", "1", "--exit-code", "0"],
        vec!["wait", "1", "--timeout", "-1"],
        vec!["wait", "1", "--timeout", "NaN"],
        vec!["wait", "1", "--timeout", "inf"],
        vec!["status"],
        vec!["restore"],
        vec!["requeue"],
    ] {
        assert_eq!(s.run(&args, "").status.code(), Some(2), "{args:?}");
        assert_eq!(fs::read(s.store.join("clips.jsonl")).unwrap(), before);
    }
}

#[test]
fn unreadable_store_is_not_treated_as_empty() {
    let s = Sandbox::new("read-error");
    fs::create_dir(s.store.join("clips.jsonl")).unwrap();
    let out = s.run(&["add"], "echo must not overwrite");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot read store"));
    assert!(s.store.join("clips.jsonl").is_dir());
}

#[test]
fn bare_repo_worktree_detects_repo_name_not_parent_dir() {
    let s = Sandbox::new("bare-wt");
    let container = s.root.join("dev");
    let bare = container.join("cool-app.git");
    let wt = container.join("cool-wt");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "--quiet"]);
    // Seed an initial commit via a temp clone so we can add a linked worktree.
    let seed = s.root.join("seed");
    fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "--quiet", "--initial-branch=main"]);
    git(&seed, &["commit", "--quiet", "--allow-empty", "-m", "init"]);
    git(&seed, &["push", "--quiet", bare.to_str().unwrap(), "main"]);
    git(&bare, &["worktree", "add", "--quiet", wt.to_str().unwrap(), "main"]);

    let out = s.out_at(&wt, &["add"], "echo hi");
    assert!(out.contains("[cool-app]"), "expected project [cool-app], got: {out}");
}

#[test]
fn pull_with_cd_and_sibling_cwd_diagnostics() {
    let s = Sandbox::new("cd-guard");
    let a = s.root.join("frontend");
    let b = s.root.join("backend");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    s.out_at(&b, &["add", "-p", "myproj"], "pytest -q");

    // Pulling from sibling directory without matching cwd should give actionable hint.
    let miss = s.run_at(&a, &["pull", "-p", "myproj", "--cwd", a.to_str().unwrap()], "");
    assert!(!miss.status.success());
    let err = String::from_utf8_lossy(&miss.stderr);
    assert!(err.contains("queued elsewhere in myproj"), "got stderr: {err}");
    assert!(err.contains("#1"), "got stderr: {err}");

    // Pulling by ID with --cd from a different cwd prepends cd.
    let with_cd = s.out_at(&a, &["pull", "1", "--cd"], "");
    assert!(
        with_cd.starts_with("cd ") && with_cd.ends_with(" && pytest -q\n"),
        "expected cd wrapper, got: {with_cd:?}"
    );
}

#[test]
fn add_after_archive_never_reuses_archived_id() {
    let s = Sandbox::new("max-id");
    s.out(&["add", "-p", "demo"], "echo one");
    s.out(&["add", "-p", "demo"], "echo two");
    s.out(&["archive", "1", "2"], "");
    let added = s.out(&["add", "-p", "demo"], "echo three");
    assert!(added.starts_with("agent-clip #3 "), "expected #3, got: {added}");
}

#[test]
fn doctor_reports_store_summary() {
    let s = Sandbox::new("doctor");
    s.out(&["add", "-p", "demo"], "echo ok");
    let out = s.out(&["doctor"], "");
    assert!(out.contains("Store:"), "{out}");
    assert!(out.contains("1 entries (1 active, 0 archived"), "{out}");
}

#[test]
fn mcp_server_handles_initialize_queue_status_replace_and_list() {
    let s = Sandbox::new("mcp");
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
            "name": "queue_command",
            "arguments": {"cmd": "rm -rf /tmp/demo-build", "note": "clean build", "project": "demo", "agent": "claude"}
        }}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
            "name": "replace_command",
            "arguments": {"id": 1, "cmd": "echo safe", "note": "updated"}
        }}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
            "name": "get_command_status",
            "arguments": {"id": 1}
        }}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {
            "name": "list_pending",
            "arguments": {"project": "demo"}
        }}),
    ];
    let payload: String = requests.iter().map(|v| format!("{v}\n")).collect();
    let out = s.out(&["mcp"], &payload);
    let replies: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(replies.len(), 6, "notification must not emit a reply: {out}");
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "agent-clip");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 5);
    let queued: Value = serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(queued["id"], 1);
    assert_eq!(queued["safety"]["level"], "danger");
    let status: Value = serde_json::from_str(replies[4]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status["cmd"], "echo safe");
    assert_eq!(status["note"], "updated");
    let listed: Value = serde_json::from_str(replies[5]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(listed["count"], 1);
}

#[test]
fn run_reports_signalled_non_tty_children_and_rejects_nul_before_delivery() {
    let s = Sandbox::new("run-termination");
    s.out(&["add"], "kill -TERM $$");
    for args in [vec!["run", "1", "--yes", "--capture"], vec!["run", "1", "--yes"]] {
        let status = s
            .command(&s.cwd, &args)
            .env("SHELL", "/bin/sh")
            .output()
            .unwrap()
            .status;
        assert_eq!(status.code(), Some(143));
        assert_eq!(s.clips()[0]["exit_code"], 143);
    }
    // The CLI already rejects NUL on add. Also defend against imported records.
    let mut clips = s.clips();
    clips.push(json!({"id":2,"cmd":"echo a\0b","copies":[]}));
    fs::write(
        s.store.join("clips.jsonl"),
        clips.iter().map(|c| format!("{c}\n")).collect::<String>(),
    )
    .unwrap();
    let rejected = s.run(&["run", "2", "--yes"], "");
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("no usable command"));
    assert_eq!(s.clips()[1]["copies"], json!([]));
}

#[test]
fn capture_drains_both_streams_and_limits_only_the_stored_tail() {
    let s = Sandbox::new("run-streams");
    let command = r#"printf '%0100000d\n' 0 >&2; printf 'unchanged\n'; printf 'Bearer   %09000d\nlast line\n' 1 >&2"#;
    s.out(&["add"], command);
    let output = s
        .command(&s.cwd, &["run", "1", "--yes", "--capture"])
        .env("SHELL", "/bin/sh")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"unchanged\n");
    assert!(output.stderr.len() > 109000);
    let clip = s.status("1");
    let tail = clip["output_tail"].as_str().unwrap();
    assert!(tail.contains("unchanged\n[long line omitted]"));
    assert!(tail.ends_with("Bearer   <redacted>\nlast line"));
    assert!(!tail.contains("0000"));
}

#[test]
fn run_captures_scrubbed_output_and_duration() {
    let s = Sandbox::new("run-capture");
    s.out(&["add", "-p", "demo"], "echo hello ghp_1234567890abcdef");
    s.out(&["run", "1", "--yes", "--capture", "-n", "verified"], "");
    let st = s.status("1");
    assert_eq!(st["status"], "succeeded");
    assert_eq!(st["exit_code"], 0);
    assert!(st["duration_ms"].is_number());
    assert_eq!(st["user_note"], "verified");
    let tail = st["output_tail"].as_str().unwrap();
    assert!(tail.contains("hello ghp_<redacted>"), "secret was not scrubbed: {tail}");
    assert!(
        !tail.contains("1234567890abcdef"),
        "secret leaked into output_tail: {tail}"
    );
}

#[test]
fn ephemeral_clip_redacts_on_completion_and_excludes_from_stats() {
    let s = Sandbox::new("ephemeral");
    s.out(&["add", "-p", "demo", "--ephemeral"], "export API_KEY=supersecret123");
    s.out(&["add", "-p", "demo", "--ephemeral"], "export API_KEY=supersecret456");
    let stats = s.out(&["stats"], "");
    assert!(
        !stats.contains("supersecret"),
        "ephemeral secret leaked into stats: {stats}"
    );
    s.out(&["done", "1"], "");
    assert_eq!(s.status("1")["cmd"], "[redacted]");
    assert_eq!(s.status("1")["redacted"], true);
}

#[test]
fn list_filters_show_meta_and_completions() {
    let s = Sandbox::new("filters");
    s.out(
        &["add", "-p", "demo", "--agent", "claude", "--group", "setup", "-n", "db"],
        "pytest -k auth",
    );
    s.out(&["add", "-p", "demo", "--agent", "codex"], "npm test");
    s.out(&["done", "2"], "");

    let only_queued = s.out(
        &[
            "ls", "--status", "queued", "--agent", "claude", "--group", "setup", "-q", "auth",
        ],
        "",
    );
    assert!(
        only_queued.contains("#1") && !only_queued.contains("#2"),
        "{only_queued}"
    );

    let meta = s.out(&["show", "1", "--meta"], "");
    assert!(
        meta.contains("Agent:    claude") && meta.contains("Group:    setup") && meta.contains("pytest -k auth"),
        "{meta}"
    );

    let zsh = s.out(&["completions", "zsh"], "");
    assert!(zsh.contains("#compdef agent-clip") && zsh.contains("mcp:"), "{zsh}");
}

#[test]
fn monthly_display_ids_reset_while_preserving_canonical_ids_and_lookup() {
    let s = Sandbox::new("monthly-ids");
    // Seed prior-month clips: one legacy (no display_id/period, ts in 2025-01) and two explicit 2026-01 clips.
    let seeded = [
        json!({"id": 499, "ts": 1736000000.0, "project": "demo", "cmd": "echo legacy-2025", "archived": true, "status": "succeeded"}),
        json!({"id": 500, "display_id": 1, "period": "2026-01", "ts": 1768000000.0, "project": "demo", "cmd": "echo jan-one", "archived": false, "status": "queued"}),
        json!({"id": 501, "display_id": 2, "period": "2026-01", "ts": 1768000100.0, "project": "demo", "cmd": "echo jan-two", "archived": true, "status": "succeeded"}),
    ];
    let body: String = seeded.iter().map(|v| format!("{v}\n")).collect();
    s.write_store(&body);

    // Adding a clip in the current month resets display_id to #1 while keeping canonical id monotonic (502).
    let added1 = s.out(&["add", "-p", "demo"], "echo cur-one");
    assert!(added1.starts_with("agent-clip #1 [demo]"), "expected #1, got: {added1}");
    let clips = s.clips();
    assert_eq!(clips[3]["id"], 502);
    assert_eq!(clips[3]["display_id"], 1);
    let cur_period = clips[3]["period"].as_str().unwrap().to_string();
    assert_ne!(cur_period, "2026-01");
    let cur_yymm = format!("{}{}", &cur_period[2..4], &cur_period[5..7]);
    let cur_short_1 = format!("{cur_yymm}-1");

    // Archiving #1 in the current month must NOT reuse display_id 1 for the next clip.
    s.out(&["archive", "1"], "");
    assert_eq!(s.status("@502")["archived"], true);
    let added2 = s.out(&["add", "-p", "demo"], "echo cur-two");
    assert!(added2.starts_with("agent-clip #2 [demo]"), "expected #2, got: {added2}");
    let clips = s.clips();
    assert_eq!(clips[4]["id"], 503);
    assert_eq!(clips[4]["display_id"], 2);

    // With @502 archived and @500 active, bare `1` resolves to active @500; `@502`, `2601-1`, and `2026-01#1` work unambiguously.
    assert_eq!(s.out(&["show", "1"], ""), "echo jan-one\n");
    assert_eq!(s.out(&["show", "@502"], ""), "echo cur-one\n");
    assert_eq!(s.out(&["show", "2601-1"], ""), "echo jan-one\n");
    assert_eq!(s.out(&["show", "2026-01#1"], ""), "echo jan-one\n");
    assert_eq!(s.out(&["show", &cur_short_1], ""), "echo cur-one\n");
    assert_eq!(s.out(&["show", "503"], ""), "echo cur-two\n");

    // Restoring @502 makes both @502 and @500 active with display_id=1; bare `1` now prefers newest (@502).
    s.out(&["restore", "@502"], "");
    assert_eq!(s.out(&["show", "1"], ""), "echo cur-one\n");
    assert_eq!(s.out(&["show", "2601-1"], ""), "echo jan-one\n");
    assert_eq!(s.out(&["show", "2026-01#1"], ""), "echo jan-one\n");
    assert_eq!(s.out(&["show", "@500"], ""), "echo jan-one\n");

    // List displays clean `#1` for current period and `2601-1` for older period.
    let listed = s.out(&["ls", "-p", "demo"], "");
    assert!(
        listed.contains("2601-1 "),
        "expected compact older ref in ls:\n{listed}"
    );
    assert!(
        listed.contains("#1   ") || listed.contains("#1    "),
        "expected clean #1 in ls:\n{listed}"
    );

    // status (text & JSON) and show --meta surface the YYMM-N short ref alongside the bare # and canonical @id.
    let st_text = s.out(&["status", "1"], "");
    assert!(
        st_text.contains(&format!("#1 ({cur_short_1}) queued")),
        "expected #1 ({cur_short_1}) in status, got: {st_text}"
    );
    assert_eq!(s.status("1")["short_id"], cur_short_1);

    let meta_cur = s.out(&["show", "1", "--meta"], "");
    assert!(
        meta_cur.starts_with("#1 [demo]") && meta_cur.contains(&format!("Ref:      {cur_short_1} (@502)")),
        "{meta_cur}"
    );
    let meta_old = s.out(&["show", "2601-1", "--meta"], "");
    assert!(
        meta_old.starts_with("2601-1 [demo]") && meta_old.contains("Ref:      2601-1 (@500)"),
        "{meta_old}"
    );

    // `wait` accepts a display ID (2 -> canonical 503) and registers/wakes on canonical ID.
    let waiter = s.start_wait("2");
    thread::sleep(Duration::from_millis(80));
    s.out(&["done", "2"], "");
    let wait_out = waiter.wait_with_output().unwrap();
    assert!(
        wait_out.status.success(),
        "{}",
        String::from_utf8_lossy(&wait_out.stderr)
    );
    let waited: Value = serde_json::from_slice(&wait_out.stdout).unwrap();
    assert_eq!(waited["id"], 503);
    assert_eq!(waited["display_id"], 2);
    assert_eq!(waited["status"], "succeeded");

    // MCP queue_command returns both canonical id and monthly display_id + period.
    let mcp_req = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "queue_command",
            "arguments": {"cmd": "echo cur-three", "project": "demo"}
        }}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "get_command_status",
            "arguments": {"id": 504}
        }}),
    ];
    let payload: String = mcp_req.iter().map(|v| format!("{v}\n")).collect();
    let mcp_out = s.out(&["mcp"], &payload);
    let replies: Vec<Value> = mcp_out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let queued: Value = serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(queued["id"], 504);
    assert_eq!(queued["display_id"], 3);
    assert_eq!(queued["period"], cur_period);
    assert!(queued["link"].as_str().unwrap().starts_with("agent-clip://copy/"));
    let st: Value = serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(st["id"], 504);
    assert_eq!(st["display_id"], 3);
}

#[test]
fn missing_target_never_runs_or_records_a_delivery_without_explicit_override() {
    let s = Sandbox::new("missing-target");
    let removed = s.root.join("old worktree");
    fs::create_dir(&removed).unwrap();
    s.out_at(&removed, &["add"], "printf ran > marker");
    fs::remove_dir(&removed).unwrap();
    let result = s.run(&["run", "@1", "--yes"], "");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("target directory"));
    assert!(!s.cwd.join("marker").exists());
    assert_eq!(s.status("@1")["copies"], json!([]));
    assert_eq!(s.status("@1")["status"], "queued");
    s.out(&["run", "@1", "--yes", "--no-cd"], "");
    assert_eq!(fs::read_to_string(s.cwd.join("marker")).unwrap(), "ran");
}

#[test]
fn cwd_filter_does_not_suppress_cd_and_failed_cd_guards_the_whole_script() {
    let s = Sandbox::new("cwd-filter");
    let target = s.root.join("someone's worktree");
    for (idx, script) in [
        "printf ok > marker",
        "false; printf ok > marker",
        "false || printf ok > marker",
        "echo first\ncat <<'END' > marker\nok\nEND",
    ]
    .iter()
    .enumerate()
    {
        fs::create_dir(&target).unwrap();
        s.out_at(&target, &["add"], script);
        let payload = s.out(&["pull", "--cwd", target.to_str().unwrap(), "--cd"], "");
        assert!(payload.starts_with("cd "), "{idx} {payload:?}");
        for shell in ["/bin/bash", "/bin/zsh"] {
            if !Path::new(shell).exists() {
                continue;
            }
            let exec = || {
                Command::new(shell)
                    .args(["-c", &payload])
                    .current_dir(&s.cwd)
                    .output()
                    .unwrap()
            };
            assert!(exec().status.success(), "{shell}: {payload}");
            assert_eq!(fs::read_to_string(target.join("marker")).unwrap().trim(), "ok");
            fs::remove_file(target.join("marker")).unwrap();
            fs::remove_dir(&target).unwrap();
            assert!(!exec().status.success(), "{shell}: {payload}");
            assert!(!s.cwd.join("marker").exists());
            fs::create_dir(&target).unwrap();
        }
        fs::remove_dir(&target).unwrap();
    }
}

fn mcp_call(request_id: i64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": { "name": name, "arguments": arguments }})
}

fn mcp_text(reply: &Value) -> Value {
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn mcp_replies(s: &Sandbox, requests: &[Value]) -> Vec<Value> {
    let input: String = requests.iter().map(|v| format!("{v}\n")).collect();
    s.out(&["mcp"], &input)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn shared_lifecycle_examples_match_cli_and_mcp() {
    let s = Sandbox::new("shared-lifecycle");
    let examples: Vec<Value> = serde_json::from_str(include_str!("../../tests/lifecycle.json")).unwrap();
    for example in examples {
        let name = example["name"].as_str().unwrap();
        let records = example["records"].as_array().unwrap();
        s.write_store(&records.iter().map(|v| format!("{v}\n")).collect::<String>());
        let id = example["target"].as_i64().unwrap();
        let canonical = format!("@{id}");
        let lookup = example["lookup"].as_str().unwrap_or(&canonical);
        let mut args = vec![example["action"].as_str().unwrap(), lookup];
        let revision = example["expected_revision"].to_string();
        if revision != "null" {
            args.extend(["--revision", &revision]);
        }
        let result = s.run(&args, "");
        assert_eq!(
            result.status.success(),
            example["denied"] != true,
            "{name}: {:?}",
            result.stderr
        );
        if example["denied"] == true {
            assert_eq!(&s.clips(), records, "{name}");
        }
        let status = s.status(&canonical);
        assert_eq!(status["status"], example["status"], "{name}");
        assert_eq!(status["revision"], example["revision"], "{name}");
        assert_eq!(status["archived"], example["archived"] == true, "{name}");
        if let Some(cmd) = example["command"].as_str() {
            assert_eq!(status["cmd"], cmd, "{name}");
        }
        for key in example["absent"].as_array().into_iter().flatten() {
            assert!(status.get(key.as_str().unwrap()).is_none(), "{name} {key}");
        }
        if let Some(history) = example["history"].as_object() {
            let last = status["history"].as_array().unwrap().last().unwrap();
            for (key, expected) in history {
                assert_eq!(last[key], *expected, "{name} {key}");
            }
        }
        let replies = mcp_replies(
            &s,
            &[
                mcp_call(1, "get_command_status", json!({"id":id})),
                mcp_call(2, "list_pending", json!({})),
            ],
        );
        assert_eq!(mcp_text(&replies[0]), status, "{name}");
        let listed = mcp_text(&replies[1]);
        let ready: Vec<_> = listed["clips"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["ready"] == true)
            .map(|c| &c["id"])
            .collect();
        assert_eq!(json!(ready), example["ready"], "{name}");
        if let Some(hidden) = example["redact"].as_str() {
            assert!(!status.to_string().contains(hidden), "{name}");
            assert!(!s.out(&["ls", "--json", "--all"], "").contains(hidden), "{name}");
            assert!(!s.out(&["show", &canonical, "--meta"], "").contains(hidden), "{name}");
            if example["action"] == "done" && example["denied"] != true {
                assert!(!json!(s.clips()).to_string().contains(hidden), "{name}");
            }
        }
    }
}

#[test]
fn expiry_and_ephemeral_retention_are_enforced_on_every_handoff() {
    let s = Sandbox::new("retention");
    s.out(&["add"], "echo original");
    s.out(&["add", "--ttl", "1h", "--ephemeral"], "echo original");
    let stricter = s.status("1");
    assert_eq!(stricter["ephemeral"], true);
    assert!(stricter["expires_at"].is_number());
    s.out(&["add", "--ttl", "2h"], "echo original");
    assert_eq!(s.clips().len(), 1);
    assert_eq!(s.status("1")["expires_at"], stricter["expires_at"]);
    s.out(&["replace", "1"], "echo secret");
    assert!(!s.clips()[0].to_string().contains("original"));
    s.out(&["run", "1", "--yes", "--capture", "--note", "secret annotation"], "");
    assert!(!s.clips()[0].to_string().contains("secret"));
    assert_eq!(s.status("1")["redacted"], true);
    let before = s.clips();
    for args in [vec!["pull", "1"], vec!["run", "1", "--yes"], vec!["retry", "1"]] {
        assert!(!s.run(&args, "").status.success(), "{args:?}");
    }
    assert_eq!(s.clips(), before);

    s.write_store("{\"id\":2,\"cmd\":\"echo hidden-expired\",\"expires_at\":1,\"group\":\"test\"}\n");
    for args in [
        vec!["pull", "2"],
        vec!["run", "2", "--yes"],
        vec!["retry", "2"],
        vec!["run", "--group", "test", "--yes", "-p", ""],
    ] {
        assert!(!s.run(&args, "").status.success(), "{args:?}");
    }
    assert!(s.clips()[0].get("copies").is_none());
    s.out(&["replace", "2"], "echo fresh");
    assert!(!s.clips()[0].to_string().contains("hidden-expired"));
    assert_eq!(s.out(&["pull", "2"], ""), "echo fresh\n");
}

#[test]
fn waits_expire_without_store_writes_and_never_follow_replacements() {
    let s = Sandbox::new("wait-for-expiry");
    s.out(&["add", "--ttl", "0.3s"], "echo hidden-expired");
    let result = s.run(&["wait", "1", "--timeout", "3", "--json"], "");
    assert_eq!(result.status.code(), Some(1));
    let cli: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(cli["expired"], true);
    assert_eq!(cli["timed_out"], false);
    assert!(!cli.to_string().contains("hidden-expired"));
    let replies = mcp_replies(
        &s,
        &[mcp_call(1, "wait_for_command", json!({"id":1, "timeout_seconds":0.5}))],
    );
    assert_eq!(mcp_text(&replies[0]), cli);

    s.out(&["replace", "1"], "echo next");
    let waiter = s.start_wait("1");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !fs::read_dir(s.store.join("waiters"))
        .unwrap()
        .flatten()
        .any(|e| e.path().extension().is_some_and(|s| s == "json"))
    {
        assert!(std::time::Instant::now() < deadline, "waiter failed to register");
        thread::sleep(Duration::from_millis(10));
    }
    s.out(&["replace", "1"], "echo later");
    s.out(&["done", "1"], "");
    let result = waiter.wait_with_output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("changed"));
    assert_eq!(fs::read_dir(s.store.join("waiters")).unwrap().count(), 0);
}

#[test]
fn mcp_filters_before_limiting_and_serves_requests_while_waiting() {
    let s = Sandbox::new("mcp-concurrent");
    s.out(&["add"], "echo queued");
    s.out(&["add"], "echo complete");
    s.out(&["done", "2"], "");
    let replies = mcp_replies(
        &s,
        &[
            mcp_call(1, "list_pending", json!({"limit":1})),
            mcp_call(
                2,
                "wait_for_command",
                json!({"id":1, "revision":0, "timeout_seconds":0.5}),
            ),
            json!({"jsonrpc":"2.0", "id":3, "method":"ping"}),
            mcp_call(4, "replace_command", json!({"id":1,"revision":0,"cmd":"echo new"})),
            mcp_call(5, "replace_command", json!({"id":1,"revision":0,"cmd":"echo stale"})),
        ],
    );
    assert_eq!(mcp_text(&replies[0])["clips"][0]["id"], 1);
    assert_eq!(replies[1]["id"], 3);
    let reply = |id| replies.iter().find(|v| v["id"] == id).unwrap();
    assert_eq!(reply(2)["result"]["isError"], true);
    assert_eq!(mcp_text(reply(4))["revision"], 1);
    assert_eq!(reply(5)["result"]["isError"], true);
    assert_eq!(s.status("1")["cmd"], "echo new");
}

#[test]
fn identity_exhaustion_fails_without_changing_the_queue() {
    let s = Sandbox::new("identity-limit");
    for rev in [i64::MAX as u64, u64::MAX] {
        let before = json!({"id": 1, "cmd": "echo original", "revision": rev, "status": "failed"});
        s.write_store(&format!("{before}\n"));
        for args in [["replace", "@1"], ["retry", "@1"]] {
            let output = s.run(&args, "echo new");
            assert!(!output.status.success(), "{args:?}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("revision limit"));
        }
        let replies = mcp_replies(
            &s,
            &[
                mcp_call(1, "replace_command", json!({"id": 1, "cmd": "echo newer"})),
                mcp_call(2, "get_command_status", json!({"id": 1})),
            ],
        );
        assert_eq!(replies[0]["result"]["isError"], true);
        assert_eq!(mcp_text(&replies[1])["cmd"], "echo original");
        assert_eq!(s.clips(), [before]);
    }
    let before = json!({"id": i64::MAX, "cmd": "echo last"});
    s.write_store(&format!("{before}\n"));
    let output = s.run(&["add"], "echo no id");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ID limit"));
    assert_eq!(s.clips(), [before]);
}

#[test]
fn versions_match_cli_mcp_and_herdr() {
    let s = Sandbox::new("versions");
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(s.out(&["--version"], "").trim(), format!("agent-clip {version}"));
    let response = mcp_replies(&s, &[json!({"jsonrpc":"2.0","id":1,"method":"initialize"})]);
    assert_eq!(response[0]["result"]["serverInfo"]["version"], version);
    let plugin = include_str!("../../herdr/herdr-plugin.toml");
    assert!(plugin.lines().any(|line| line == format!("version = \"{version}\"")));
}
