use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

struct Store(PathBuf);

impl Store {
    fn new(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("agent-clip-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Store(dir)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-clip"));
        command
            .args(args)
            .env("HOME", &self.0)
            .env("AGENT_CLIP_DIR", &self.0)
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env("CODEX_HOME", self.0.join("codex"))
            // Keep herdr-sync away from any real herdr session.
            .env("XDG_CONFIG_HOME", &self.0)
            .env_remove("HERDR_SOCKET_PATH")
            // Don't tag test clips with this session's herdr pane or Herdr app terminal.
            .env_remove("HERDR_PANE_ID")
            .env_remove("HC_TERMINAL_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self.command(args).spawn().unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }

    fn out(&self, args: &[&str], stdin: &str) -> String {
        let o = self.run(args, stdin);
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    }

    fn lines(&self) -> Vec<String> {
        fs::read_to_string(self.0.join("clips.jsonl"))
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn add_preserves_heredoc_bytes_and_dedupes_pending() {
    let s = Store::new("add");
    let cmd = "echo \"$HOME\" 'a b'\nsecond line";
    assert_eq!(
        s.out(&["add", "-p", "demo", "-n", "note"], &format!("{cmd}\n")),
        "agent-clip #1 [demo] echo \"$HOME\" 'a b' …\n"
    );
    assert_eq!(s.out(&["show", "1"], ""), format!("{cmd}\n"));
    assert!(s.out(&["add", "-p", "demo"], cmd).contains("#1 [demo]"));
    assert_eq!(s.lines().len(), 1);
    s.out(&["pull", "-p", "demo"], "");
    assert!(s.out(&["add", "-p", "demo"], cmd).starts_with("agent-clip #2 "));
}

#[test]
fn argv_is_shell_quoted() {
    let s = Store::new("argv");
    s.out(&["add", "-p", "x", "--", "git", "commit", "-m", "a b; c"], "");
    assert_eq!(s.out(&["show", "1"], ""), "git commit -m 'a b; c'\n");
}

#[test]
fn pull_prefers_newest_uncopied_and_records_copy() {
    let s = Store::new("pull");
    s.out(&["add", "-p", "x"], "one");
    s.out(&["add", "-p", "x"], "two");
    assert_eq!(s.out(&["pull", "-p", "x"], ""), "two\n");
    assert_eq!(s.out(&["pull", "-p", "x"], ""), "one\n");
    assert_eq!(s.out(&["pull", "-p", "x"], ""), "two\n");
    let o = s.run(&["pull", "-p", "nope"], "");
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn archive_hides_and_keeps_unparseable_lines() {
    let s = Store::new("archive");
    s.out(&["add", "-p", "x"], "one");
    fs::OpenOptions::new()
        .append(true)
        .open(s.0.join("clips.jsonl"))
        .unwrap()
        .write_all(b"not json\n")
        .unwrap();
    s.out(&["add", "-p", "x"], "two");
    assert_eq!(s.out(&["archive", "1"], ""), "archived 1 clip(s)\n");
    let lines = s.lines();
    assert_eq!(lines[1], "not json");
    assert!(!s.out(&["ls"], "").contains("one"));
    assert!(s.out(&["ls", "-a"], "").contains("x #1"));
}

#[test]
fn missing_id_and_bad_usage() {
    let s = Store::new("errors");
    assert_eq!(s.run(&["show", "9"], "").status.code(), Some(1));
    assert_eq!(s.run(&["ls", "--bogus"], "").status.code(), Some(2));
    assert_eq!(s.run(&["frob"], "").status.code(), Some(2));
}

#[test]
fn stats_groups_shapes() {
    let s = Store::new("stats");
    s.out(&["add", "-p", "a"], "git commit -m 'one' 12");
    s.out(&["add", "-p", "b"], "git commit -m \"two\" 345");
    let out = s.out(&["stats"], "");
    assert!(
        out.contains("     2  git commit -m <str> <n>\n        projects: a, b\n"),
        "{out}"
    );
}

#[test]
fn mv_project_retags_all_clips() {
    let s = Store::new("mv");
    s.out(&["add", "-p", "old"], "one");
    s.out(&["add", "-p", "old"], "two");
    s.out(&["add", "-p", "keep"], "three");
    s.out(&["archive", "1"], "");
    assert_eq!(
        s.out(&["mv-project", "old", "new"], ""),
        "moved 2 clip(s) from old to new\n"
    );
    assert!(s.out(&["ls", "-a", "-p", "new"], "").contains("#1"));
    assert_eq!(s.out(&["ls", "-a", "-p", "old"], ""), "");
    assert!(s.out(&["ls", "-p", "keep"], "").contains("three"));
    assert_eq!(s.run(&["mv-project", "old"], "").status.code(), Some(2));
}

#[test]
fn add_records_origin_and_focus_needs_herdr() {
    let s = Store::new("origin");
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-clip"))
        .args(["add", "--", "true"])
        .env("AGENT_CLIP_DIR", &s.0)
        .env("XDG_CONFIG_HOME", &s.0)
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HC_TERMINAL_ID")
        .env("HERDR_PANE_ID", "p7")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    let clip: serde_json::Value = serde_json::from_str(&s.lines()[0]).unwrap();
    assert_eq!(clip["herdr_pane"], "p7");
    assert!(clip.get("hc_terminal").is_none());

    s.out(&["add", "--", "false"], "");
    let o = s.run(&["focus", "2"], "");
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("not queued from herdr"));
}

#[test]
fn detached_codex_resolves_herdr_at_add_and_focus_without_guessing() {
    use serde_json::{json, Value};

    let s = Store::new("codex-herdr");
    let core = s.0.join("state/herdr-core/default/terminals.json");
    let index = s.0.join("codex/session_index.jsonl");
    let app = s.0.join(".local/bin/herdr-app");
    for path in [&core, &index, &app] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    fs::write(&app, "#!/bin/sh\necho \"$@\" >> \"$HOME/focused\"\n").unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
    let names = concat!(
        "{\"id\":\"thread\",\"thread_name\":\"Old title\"}\n",
        "{\"id\":\"thread\",\"thread_name\":\"Fix copy\"}\n",
        "{\"id\":\"other\",\"thread_name\":\"Fix copy again\"}\n"
    );
    fs::write(&index, names).unwrap();
    let terminal = |address: &str, title: &str| json!({"address":address, "title":title, "state":"live", "cwd":"/same", "status":{"app":"codex"}});
    let mut state = json!({"terminals":{
        "1": terminal("t1", "Fix copy again | same"),
        "2": terminal("t2", "⠏ Fix copy | same"),
        "3": terminal("t3", "Fix copy | same"),
        "4": terminal("t4", "Fix copy | same"),
        "5": terminal("t5", "Old title | same")
    }});
    state["terminals"]["3"]["state"] = json!("finished");
    state["terminals"]["4"]["status"]["app"] = json!("claude-code");
    fs::write(&core, state.to_string()).unwrap();
    let add = |cmd: &str| {
        let result = s
            .command(&["add", "--agent", "codex", "--", cmd])
            .env_remove("CLAUDE_SESSION_ID")
            .env("CODEX_THREAD_ID", "thread")
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        serde_json::from_str::<Value>(s.lines().last().unwrap()).unwrap()
    };
    let mut clip = add("one");
    assert_eq!(clip["session_id"], "thread");
    if clip["tty"].is_string() {
        // A developer running cargo test in a terminal has a real tty.
        assert!(clip.get("hc_terminal").is_none());
    } else {
        assert_eq!(clip["hc_terminal"], "t2");
    }
    assert!(!clip.to_string().contains("Fix copy"));

    // Simulate a clip from before recovery was available, or before a
    // title appeared. Use a permanent ID different from its monthly ID.
    let record = clip.as_object_mut().unwrap();
    record.remove("tty");
    record.remove("hc_terminal");
    clip["id"] = json!(42);
    fs::write(s.0.join("clips.jsonl"), format!("{clip}\n")).unwrap();
    state["terminals"]["2"]["title"] = json!("[ . ] Action Required | Fix copy | same");
    fs::write(&core, state.to_string()).unwrap();
    assert_eq!(s.out(&["focus", "@42"], ""), "herdr-app\n");
    assert_eq!(s.out(&["focus", "--any", "@42"], ""), "herdr-app\n");

    state["terminals"]["6"] = terminal("t6", "Fix copy | same");
    fs::write(&core, state.to_string()).unwrap();
    assert!(!s.run(&["focus", "@42"], "").status.success());
    assert!(add("two").get("hc_terminal").is_none());
    state["terminals"]["6"]["title"] = json!("Other | Fix copy");
    fs::write(&core, state.to_string()).unwrap();
    fs::write(
        &index,
        format!("{names}{{\"id\":\"another\",\"thread_name\":\"Fix copy\"}}\n"),
    )
    .unwrap();
    assert!(!s.run(&["focus", "@42"], "").status.success());
    fs::write(&core, "{").unwrap();
    assert!(add("three").get("hc_terminal").is_none());
    // Missing or unreadable indexes must not affect an explicit terminal.
    clip["hc_terminal"] = json!("t7");
    fs::write(s.0.join("clips.jsonl"), format!("{clip}\n")).unwrap();
    assert_eq!(s.out(&["focus", "@42"], ""), "herdr-app\n");
    assert_eq!(
        fs::read_to_string(s.0.join("focused")).unwrap(),
        "do agent.focus --terminal t2\ndo agent.focus --terminal t2\ndo agent.focus --terminal t7\n"
    );
}
