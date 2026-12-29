//! Two isolated stores joined by a stand-in for Herdr's `hc exec --on`.

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_agent-clip");

/// Runs the requested program against the other machine's store, or fails like a lost connection.
const FAKE_HC: &str = r#"#!/bin/sh
here=$(dirname "$0")
if [ -e "$here/offline" ]; then
  echo '{"error":{"hint":"","kind":"machine_offline","message":"not connected"}}' >&2
  exit 1
fi
shift
while :; do
  case $1 in --on|--timeout) shift 2;; --stdin) shift;; *) break;; esac
done
export HOME="$here/mini" AGENT_CLIP_DIR="$here/mini"
export XDG_STATE_HOME="$here/mini/state" CODEX_HOME="$here/mini/codex"
exec "$@"
"#;

struct Pair {
    root: PathBuf,
    watcher: Option<Child>,
}

impl Pair {
    fn new(name: &str) -> Pair {
        let root = std::env::temp_dir().join(format!("agent-clip-remote-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for machine in ["laptop", "mini"] {
            fs::create_dir_all(root.join(machine)).unwrap();
        }
        let hc = root.join("hc");
        fs::write(&hc, FAKE_HC).unwrap();
        fs::set_permissions(&hc, fs::Permissions::from_mode(0o755)).unwrap();
        Pair { root, watcher: None }
    }

    fn command(&self, machine: &str, args: &[&str]) -> Command {
        let home = self.root.join(machine);
        let mut c = Command::new(BIN);
        c.args(args)
            .current_dir(&home)
            .env("HOME", &home)
            .env("AGENT_CLIP_DIR", &home)
            .env("AGENT_CLIP_HC_BIN", self.root.join("hc"))
            .env("XDG_CONFIG_HOME", &home)
            .env("XDG_STATE_HOME", home.join("state"))
            .env("CODEX_HOME", home.join("codex"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in ["HERDR_SOCKET_PATH", "HERDR_PANE_ID", "HC_TERMINAL_ID"] {
            c.env_remove(key);
        }
        c
    }

    fn run(&self, machine: &str, args: &[&str], stdin: &str) -> Output {
        let mut child = self.command(machine, args).spawn().unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }

    fn out(&self, machine: &str, args: &[&str], stdin: &str) -> String {
        let o = self.run(machine, args, stdin);
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    }

    fn fails(&self, machine: &str, args: &[&str]) -> String {
        let o = self.run(machine, args, "");
        assert!(!o.status.success(), "{args:?} succeeded");
        String::from_utf8(o.stderr).unwrap()
    }

    fn follow(&self) {
        self.out("laptop", &["remote", "add", "mini", "--command", BIN], "");
    }

    fn sync(&self) {
        self.out("laptop", &["remote", "sync"], "");
    }

    fn rows(&self, machine: &str) -> Vec<Value> {
        fs::read_to_string(self.root.join(machine).join("clips.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn save(&self, machine: &str, rows: &[Value]) {
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        fs::write(self.root.join(machine).join("clips.jsonl"), text).unwrap();
    }

    fn watch(&mut self) {
        // Keep stdin open: the watcher stops when its owner closes it.
        self.watcher = Some(
            self.command("laptop", &["remote", "watch", "--attached"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
    }

    fn eventually(&self, what: &str, check: impl Fn() -> bool) {
        let started = Instant::now();
        while !check() {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "timed out waiting for {what}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        if let Some(mut child) = self.watcher.take() {
            drop(child.stdin.take());
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn clips_arrive_labelled_and_results_return() {
    let p = Pair::new("roundtrip");
    p.out("laptop", &["add", "-p", "app"], "echo here");
    let queued = p.out("mini", &["add", "-p", "app", "-n", "log in"], "gh auth login");
    p.follow();

    // The link its agent printed finds the same clip here, whatever its ID is on this machine.
    let meta = p.out("laptop", &["show", "mini#1", "--meta"], "");
    let link = meta
        .lines()
        .find_map(|l| l.trim().strip_prefix("Link:"))
        .unwrap()
        .trim();
    assert!(queued.contains(link), "{queued}");
    assert!(p.rows("laptop").iter().all(|r| r.get("link").is_none()));

    let list = p.out("laptop", &["ls"], "");
    assert!(list.contains("mini#1") && list.contains("gh auth login"), "{list}");
    // The laptop's own numbering and lookups are unaffected.
    assert_eq!(p.out("laptop", &["show", "1"], ""), "echo here\n");
    assert_eq!(p.out("laptop", &["show", "mini#1"], ""), "gh auth login\n");
    assert!(p
        .out("laptop", &["add", "-p", "app"], "echo next")
        .starts_with("agent-clip #2 "));

    p.out("laptop", &["done", "mini#1", "-n", "worked"], "");
    p.sync();
    let remote = &p.rows("mini")[0];
    assert_eq!(remote["status"], "succeeded");
    assert_eq!(remote["user_note"], "worked");
    assert_eq!(remote["history"].as_array().unwrap().len(), 2);
    assert!(remote.get("machine").is_none() && remote.get("peer").is_none());

    // A second pass has nothing left to say, and neither store changes.
    let before = (p.rows("laptop"), p.rows("mini"));
    p.sync();
    assert_eq!(before, (p.rows("laptop"), p.rows("mini")));
}

#[test]
fn commands_for_another_machine_never_load_here() {
    let p = Pair::new("local-only");
    // Both machines use the same path, so only the machine name tells the clips apart.
    let cwd = p.root.to_str().unwrap().to_owned();
    p.out("mini", &["add", "-p", "app", "--cwd", &cwd], "rm -rf build");
    p.follow();
    let pull = ["pull", "-p", "app", "--cwd", &cwd];
    assert!(p.fails("laptop", &pull).contains("nothing queued"));
    for args in [&["pull", "mini#1"][..], &["run", "mini#1", "--yes"]] {
        let error = p.fails("laptop", args);
        assert!(error.contains("mini#1 runs on mini"), "{error}");
    }
    assert!(p.fails("laptop", &["copy"]).contains("nothing to copy"));
    assert_eq!(p.rows("laptop")[0]["status"], "queued");

    // The same request made here is a separate clip.
    p.out("laptop", &["add", "-p", "app", "--cwd", &cwd], "rm -rf build");
    assert_eq!(p.rows("laptop").len(), 2);
    assert_eq!(p.out("laptop", &pull, ""), "rm -rf build\n");
    assert_eq!(p.rows("laptop")[0]["status"], "queued");

    p.out("laptop", &["archive", "-p", "app"], "");
    let archived: Vec<_> = p.rows("laptop").iter().map(|r| r["archived"].clone()).collect();
    assert_eq!(archived, [json!(false), json!(true)]);
}

#[test]
fn group_steps_stay_ordered_per_machine() {
    let p = Pair::new("groups");
    let cwd = p.root.to_str().unwrap().to_owned();
    let add = ["add", "-p", "app", "--group", "setup", "--cwd", &cwd];
    p.out("laptop", &add, "local one");
    p.out("mini", &add, "one");
    p.out("mini", &add, "two");
    p.follow();
    assert!(p.fails("laptop", &["done", "mini#2"]).contains("earlier group step"));
    p.out("laptop", &["done", "mini#1"], "");
    p.out("laptop", &["done", "mini#2"], "");
    p.sync();
    assert!(p.rows("mini").iter().all(|r| r["status"] == "succeeded"));
    assert_eq!(p.rows("laptop")[0]["status"], "queued");
}

#[test]
fn a_command_replaced_on_its_machine_beats_an_older_result() {
    let p = Pair::new("conflict");
    p.out("mini", &["add", "-p", "app"], "first");
    p.follow();
    p.out("laptop", &["done", "mini#1"], "");
    p.out("mini", &["replace", "1"], "second");
    p.sync();
    for machine in ["mini", "laptop"] {
        let row = &p.rows(machine)[0];
        assert_eq!((&row["cmd"], &row["status"]), (&json!("second"), &json!("queued")));
    }
}

#[test]
fn concurrent_edits_to_one_revision_are_combined() {
    let p = Pair::new("merge");
    p.out("mini", &["add", "-p", "app"], "make");
    p.follow();
    p.out("mini", &["failed", "1", "--exit-code", "3"], "");
    p.out("laptop", &["archive", "mini#1"], "");
    p.sync();
    let row = &p.rows("mini")[0];
    assert_eq!((&row["status"], &row["exit_code"]), (&json!("failed"), &json!(3)));
    assert_eq!(row["archived"], true);

    // Restoring and retrying here carries the new revision over.
    p.out("laptop", &["requeue", "mini#1"], "");
    p.sync();
    let row = &p.rows("mini")[0];
    assert_eq!((&row["status"], &row["revision"]), (&json!("queued"), &json!(1)));
    assert_eq!(row["archived"], false);
    assert!(row.get("exit_code").is_none());
}

#[test]
fn ephemeral_text_is_redacted_on_both_machines() {
    let p = Pair::new("ephemeral");
    p.out("mini", &["add", "-p", "app", "--ephemeral"], "login --token hunter2");
    p.follow();
    p.out("laptop", &["done", "mini#1"], "");
    p.sync();
    for machine in ["laptop", "mini"] {
        let text = fs::read_to_string(p.root.join(machine).join("clips.jsonl")).unwrap();
        assert!(!text.contains("hunter2"), "{machine} kept the secret");
    }
}

#[test]
fn origins_point_at_the_machine_through_herdr() {
    let p = Pair::new("origin");
    p.save(
        "mini",
        &[json!({
            "id": 7, "display_id": 7, "ts": 1.0, "project": "app", "cwd": "/srv/app", "cmd": "make",
            "agent": "codex", "copies": [], "archived": false, "status": "queued", "revision": 0,
            "hc_terminal": "t13", "hc_space": "sp1", "hc_tab": "tb1", "tty": "/dev/ttys001",
            "herdr_pane": "p1", "herdr_socket": "/tmp/x.sock", "custom": "kept"
        })],
    );
    p.follow();
    let row = &p.rows("laptop")[0];
    assert_eq!(row["hc_terminal"], "mini/t13");
    assert_eq!(
        (&row["hc_space"], &row["hc_tab"]),
        (&json!("mini/sp1"), &json!("mini/tb1"))
    );
    assert_eq!((&row["machine"], &row["custom"]), (&json!("mini"), &json!("kept")));
    for key in ["tty", "herdr_pane", "herdr_socket"] {
        assert!(row.get(key).is_none(), "{key} refers to the other machine");
    }
}

#[test]
fn both_directions_do_not_echo() {
    let p = Pair::new("echo");
    p.out("mini", &["add", "-p", "app"], "theirs");
    p.follow();
    // The mini exports only clips queued there, so a mirrored row can't come back as a new clip.
    let export: Value = serde_json::from_str(&p.out("laptop", &["remote", "export"], "")).unwrap();
    assert_eq!(export["clips"], json!([]));
    let forged = json!({"protocol": 1, "changes": [{"id": 1, "base_revision": 0, "revision": 0, "fields": {}, "archived": true}]});
    let reply: Value = serde_json::from_str(&p.out("laptop", &["remote", "apply"], &forged.to_string())).unwrap();
    assert_eq!(reply["missing"], json!([1]));
    assert_eq!(p.rows("laptop")[0]["archived"], false);
}

#[test]
fn unfollowing_keeps_history_and_leaves_the_other_queue_alone() {
    let p = Pair::new("unfollow");
    p.out("mini", &["add", "-p", "app"], "make");
    p.follow();
    p.out("laptop", &["remote", "rm", "mini"], "");
    let row = &p.rows("laptop")[0];
    assert_eq!(row["archived"], true);
    assert!(row.get("peer").is_none());
    // Following again brings the clip back without sending that archive.
    p.follow();
    p.sync();
    assert_eq!(p.rows("mini")[0]["archived"], false);
    assert!(p.out("laptop", &["ls"], "").contains("mini#1"));
}

#[test]
fn setup_problems_are_explained() {
    let p = Pair::new("errors");
    for name in ["2612", "-x", "a b", "a#b", "12"] {
        assert!(
            !p.run("laptop", &["remote", "add", "--", name], "").status.success(),
            "{name}"
        );
    }
    let missing = p.fails(
        "laptop",
        &["remote", "add", "mini", "--command", "/nonexistent/agent-clip"],
    );
    assert!(missing.contains("not installed on mini"), "{missing}");
    fs::write(p.root.join("offline"), "").unwrap();
    let offline = p.fails("laptop", &["remote", "add", "mini", "--command", BIN]);
    assert!(offline.contains("mini: not connected"), "{offline}");
    // Nothing is saved until a connection has worked.
    assert!(!p.root.join("laptop/machines.json").exists());
    assert!(p.out("laptop", &["remote", "ls"], "").contains("not following"));
}

#[test]
fn watching_delivers_both_ways_and_survives_an_outage() {
    let mut p = Pair::new("watch");
    p.follow();
    p.watch();
    p.eventually("the connection", || {
        p.out("laptop", &["remote", "ls"], "").contains("mini  connected")
    });

    let started = Instant::now();
    p.out("mini", &["add", "-p", "app"], "make");
    p.eventually("a new clip", || p.rows("laptop").len() == 1);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );

    // An agent blocked on the mini shows as waiting here, and wakes when it is marked done here.
    let waiting = p
        .command("mini", &["wait", "1", "--timeout", "20", "--agent", "codex"])
        .spawn()
        .unwrap();
    p.eventually("the waiting badge", || p.out("laptop", &["ls"], "").contains('⏳'));
    p.out("laptop", &["done", "mini#1"], "");
    assert_eq!(waiting.wait_with_output().unwrap().status.code(), Some(0));
    p.eventually("the badge to clear", || !p.out("laptop", &["ls"], "").contains('⏳'));

    // Edits made while disconnected are kept, then sent.
    fs::write(p.root.join("offline"), "").unwrap();
    p.out("mini", &["add", "-p", "app"], "second");
    p.eventually("the outage", || {
        p.out("laptop", &["remote", "ls"], "").contains("not connected")
    });
    p.out("laptop", &["archive", "mini#1"], "");
    assert_eq!(p.rows("mini")[0]["archived"], false);
    fs::remove_file(p.root.join("offline")).unwrap();
    p.eventually("the queued edit", || p.rows("mini")[0]["archived"] == true);
    p.eventually("the missed clip", || {
        p.rows("laptop").iter().any(|r| r["cmd"] == "second")
    });
}
