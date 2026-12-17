use serde_json::Value;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn archive_copied_does_not_hide_a_pending_retry() {
    let root = std::env::temp_dir().join(format!("agent-clip-review-retry-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let run = |args: &[&str], input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agent-clip"))
            .args(args)
            .env("AGENT_CLIP_DIR", &root)
            .env("XDG_CONFIG_HOME", &root)
            .env("XDG_STATE_HOME", &root)
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("HC_TERMINAL_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        output.stdout
    };
    run(&["add"], "echo retry");
    run(&["pull", "1"], "");
    run(&["requeue", "1"], "");
    run(&["archive", "--copied"], "");
    let clip: Value = serde_json::from_slice(&run(&["status", "1", "--json"], "")).unwrap();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(clip["status"], "queued");
    assert_eq!(clip["copies"].as_array().unwrap().len(), 1);
    assert_eq!(
        clip["archived"], false,
        "historical copies must not archive a queued retry"
    );
}

#[test]
fn stale_completion_cannot_finish_a_replacement_or_retry() {
    let root = std::env::temp_dir().join(format!("agent-clip-review-revision-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let run = |args: &[&str], input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agent-clip"))
            .args(args)
            .env("AGENT_CLIP_DIR", &root)
            .env("XDG_CONFIG_HOME", &root)
            .env("XDG_STATE_HOME", &root)
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("HC_TERMINAL_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    };
    let out = |args: &[&str], input: &str| {
        let result = run(args, input);
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        result.stdout
    };
    out(&["add"], "echo original");
    let delivered = String::from_utf8(out(&["pull", "1", "--with-token"], "")).unwrap();
    let header = delivered.lines().next().unwrap();
    let (id, revision) = header.split_once(':').expect("delivery token is ID:REVISION");
    assert_eq!(id, "1");
    out(&["replace", "1"], "echo replacement");
    let before = fs::read(root.join("clips.jsonl")).unwrap();
    let stale = run(&["done", "1", "--revision", revision], "");
    assert!(!stale.status.success());
    assert_eq!(fs::read(root.join("clips.jsonl")).unwrap(), before);
    let replaced: Value = serde_json::from_slice(&out(&["status", "1", "--json"], "")).unwrap();
    assert_eq!(replaced["status"], "queued");
    assert_eq!(replaced["cmd"], "echo replacement");

    let current = String::from_utf8(out(&["pull", "1", "--with-token"], "")).unwrap();
    let (_, revision) = current.lines().next().unwrap().split_once(':').unwrap();
    out(&["failed", "1", "--revision", revision, "--exit-code", "7"], "");
    out(&["requeue", "1"], "");
    let before = fs::read(root.join("clips.jsonl")).unwrap();
    assert!(!run(&["done", "1", "--revision", revision], "").status.success());
    assert_eq!(fs::read(root.join("clips.jsonl")).unwrap(), before);
    let retry: Value = serde_json::from_slice(&out(&["status", "1", "--json"], "")).unwrap();
    assert_eq!(retry["status"], "queued");
    assert_eq!(retry["copies"].as_array().unwrap().len(), 2);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_deduplicates_and_counts_only_actual_changes() {
    let root = std::env::temp_dir().join(format!("agent-clip-review-archive-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let out = |args: &[&str], input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agent-clip"))
            .args(args)
            .env("AGENT_CLIP_DIR", &root)
            .env("XDG_CONFIG_HOME", &root)
            .env("XDG_STATE_HOME", &root)
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("HC_TERMINAL_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    out(&["add"], "echo one");
    out(&["add"], "echo two");
    assert_eq!(out(&["archive", "1", "1"], ""), "archived 1 clip(s)\n");
    assert_eq!(out(&["archive", "1"], ""), "archived 0 clip(s)\n");
    assert_eq!(out(&["archive", "1", "2"], ""), "archived 1 clip(s)\n");
    let clip: Value = serde_json::from_str(&out(&["status", "1", "--json"], "")).unwrap();
    let last = clip["history"].as_array().unwrap().last().unwrap();
    assert_eq!(last["action"], "archive");
    assert_eq!(last["archived"], false);
    fs::remove_dir_all(root).unwrap();
}
