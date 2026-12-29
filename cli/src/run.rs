//! Interactive closed-loop PTY runner (`agent-clip run`) and editor (`agent-clip edit`).
//!
//! `run` displays the full command, target directory, and safety badges, waits for explicit human
//! confirmation, executes the command inside a real PTY (so `sudo`, 2FA, logins, and colors work
//! natively), records exit status + duration + optional scrubbed output tail, and walks `--group`
//! sequences step by step.

use super::{
    current_period, detect_project, die, directory_identity, emit, herdr, lock, parse, paths, py_strip, require_ready,
    safety, same_directory, terminal, visible, workflow, Clip, GroupBlockers, Store, PROJECT,
};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static WINCH_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_winch(_: libc::c_int) {
    WINCH_FLAG.store(true, Ordering::Relaxed);
}

// Run under the writer lock, after returning from the terminal/editor. Also compare
// fields that older clients can change without advancing the revision.
fn check_review(s: &Store, expected: &Clip) -> Result<usize, String> {
    let i = s.reviewed_index(expected.review_key())?;
    let c = s.clip(i);
    if c.cmd != expected.cmd
        || c.cwd() != expected.cwd()
        || c.project() != expected.project()
        || c.group() != expected.group()
        || c.note() != expected.note()
        || c.archived() != expected.archived()
        || c.state() != expected.state()
    {
        return Err("clip changed since review; review the new command first".into());
    }
    c.available_command()?;
    Ok(i)
}

fn reviewed(s: &Store, expected: &Clip) -> usize {
    check_review(s, expected).unwrap_or_else(|e| die(&e))
}

pub fn cmd_edit(args: &[String]) {
    let a = parse(args, &[("n", "note", true)], false);
    a.max_pos(1);
    let Some(id) = a.pos.first() else {
        super::usage_error("a clip ID is required")
    };
    let p = paths();
    let expected = {
        let s = Store::load_for_ids(&p, &[id]);
        s.clip(s.find(id)).clone()
    };
    let display_label = expected.label(&current_period());
    let original = expected.available_command().unwrap_or_else(|e| die(e));
    let Some(updated) = open_in_editor(original) else {
        die("editor cancelled or failed");
    };
    let trimmed = updated.trim_matches('\n');
    if py_strip(trimmed).is_empty() {
        die("empty command; clip unchanged");
    }
    if trimmed == original && a.val("note").is_none() {
        emit(&format!("clip {display_label} unchanged\n"));
        return;
    }
    let _lock = lock(&p);
    let mut s = Store::load_for_canonical_id(&p, expected.id());
    let i = reviewed(&s, &expected);
    workflow::replace_clip(&mut s, i, trimmed, a.val("note")).unwrap_or_else(|e| die(e));
    s.save(&p);
    emit(&format!("replaced {display_label}\n"));
}

fn open_in_editor(initial: &str) -> Option<String> {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "vi".into());
    let tmp = std::env::temp_dir().join(format!("agent-clip-edit-{}.sh", std::process::id()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .ok()?;
    if writeln!(file, "{initial}").is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    drop(file);
    let status = Command::new("/bin/sh")
        .args(["-c", &format!("{editor} \"$1\""), "sh", &tmp.to_string_lossy()])
        .status();
    let content = fs::read_to_string(&tmp).ok();
    let _ = fs::remove_file(&tmp);
    status.ok()?.success().then_some(content?)
}

pub fn cmd_run(args: &[String]) {
    let a = parse(
        args,
        &[
            PROJECT,
            ("", "cwd", true),
            ("", "group", true),
            ("", "capture", false),
            ("", "no-cd", false),
            ("n", "note", true),
            ("y", "yes", false),
        ],
        false,
    );
    a.max_pos(1);
    let capture = a.flag("capture");
    let no_cd = a.flag("no-cd");
    let group_mode = a.val("group").is_some() && a.pos.is_empty();
    let explicit_note = a.val("note").map(String::from);

    // An unattended group run covers only the outstanding revisions present
    // when --yes was given. Late arrivals and replacements require a new run.
    let mut approved = None;
    let mut stepped = false;
    'steps: loop {
        let p = paths();
        let selected = {
            let s = match a.pos.first() {
                Some(id) => Store::load_active_and_ids(&p, &[id]),
                None => Store::load_active(&p),
            };
            let idx = match a.pos.first() {
                Some(id) => s.find(id),
                None => {
                    let caller_cwd = directory_identity(
                        &a.val("cwd")
                            .map(PathBuf::from)
                            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
                    );
                    let project = a
                        .val("project")
                        .map_or_else(|| detect_project(Path::new(&caller_cwd)), String::from);
                    let local = a.val("cwd").is_some() || a.val("project").is_none();
                    let blockers = GroupBlockers::new(&s);
                    let matching: Vec<_> = visible(&s, false, Some(&project))
                        .into_iter()
                        .filter(|(_, c)| c.machine().is_none())
                        .filter(|(_, c)| {
                            (!local || c.cwd().is_empty() || same_directory(c.cwd(), &caller_cwd))
                                && a.val("group").is_none_or(|g| c.group() == Some(g))
                        })
                        .collect();
                    if group_mode && a.flag("yes") {
                        approved.get_or_insert_with(|| {
                            matching
                                .iter()
                                .filter(|(_, c)| c.state() != "succeeded")
                                .map(|(_, c)| c.review_key())
                                .collect::<std::collections::HashSet<_>>()
                        });
                    }
                    let shown: Vec<_> = matching.iter().copied().filter(|(_, c)| blockers.is_ready(c)).collect();
                    let pick = if group_mode {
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
                    match pick {
                        Some(i) => i,
                        None if group_mode => {
                            if matching.is_empty() && !stepped {
                                die("no active group with that name in this project and directory");
                            }
                            if matching.iter().any(|(_, c)| c.state() != "succeeded") {
                                die("group has an unavailable step; replace it or archive it to continue");
                            }
                            emit("group complete.\n");
                            return;
                        }
                        None => die(&format!("nothing ready to run for {project}")),
                    }
                }
            };
            if let Some(keys) = approved.as_mut() {
                if !keys.remove(&s.clip(idx).review_key()) {
                    die("group changed during execution; review the outstanding steps before continuing");
                }
            }
            require_ready(&s, idx);
            s.clip(idx).require_local().unwrap_or_else(|e| die(&e));
            s.clip(idx).clone()
        };

        let mut expected = selected;
        let id = expected.id();
        let display_label = expected.label_with_short();
        let mut edited = false;
        while !a.flag("yes") {
            let cmd = expected.available_command().unwrap_or_else(|e| die(e));
            match confirm_on_tty(&expected, cmd, no_cd) {
                Confirm::Run => break,
                Confirm::Edit => {
                    let Some(new_cmd) = open_in_editor(cmd) else {
                        emit("cancelled.\n");
                        return;
                    };
                    let trimmed = new_cmd.trim_matches('\n');
                    if py_strip(trimmed).is_empty() {
                        die("empty command; clip unchanged");
                    }
                    if trimmed != cmd {
                        let _lock = lock(&p);
                        let mut s = Store::load_active_and_canonical_id(&p, id);
                        let i = reviewed(&s, &expected);
                        require_ready(&s, i);
                        workflow::replace_clip(&mut s, i, trimmed, None).unwrap_or_else(|e| die(e));
                        s.save(&p);
                        expected = s.clip(i).clone();
                        edited = true;
                    }
                    // Editing never grants consent to run the result.
                }
                Confirm::Skip => {
                    {
                        let _lock = lock(&p);
                        let mut s = Store::load_active_and_canonical_id(&p, id);
                        let i = reviewed(&s, &expected);
                        require_ready(&s, i);
                        if workflow::archive_clip(&mut s, i) {
                            s.save(&p);
                        }
                    }
                    herdr::trigger_sync_async();
                    emit(&format!("skipped (archived) {display_label}\n"));
                    if group_mode {
                        stepped = true;
                        continue 'steps;
                    }
                    return;
                }
                Confirm::Quit => {
                    emit("cancelled.\n");
                    return;
                }
            }
        }

        let run_dir = (!no_cd && !expected.cwd().is_empty()).then(|| PathBuf::from(expected.cwd()));
        let cmd = {
            let _lock = lock(&p);
            let mut s = Store::load_active_and_canonical_id(&p, id);
            let i = reviewed(&s, &expected);
            let cmd = require_ready(&s, i).to_owned();
            if let Some(dir) = &run_dir {
                if !dir.is_dir() {
                    die(&format!(
                        "target directory unavailable: {} (use --no-cd to run here explicitly)",
                        dir.display()
                    ));
                }
            }
            s.record_delivery(i, "inserted");
            s.save(&p);
            expected = s.clip(i).clone();
            cmd
        };
        herdr::trigger_sync_async();

        let started = Instant::now();
        let (code, captured) = run_in_pty(&cmd, run_dir.as_deref(), capture);
        let duration_ms = started.elapsed().as_millis() as u64;

        let output_tail = if capture {
            let trimmed = captured.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        } else {
            None
        };

        {
            let _lock = lock(&p);
            let mut s = Store::load_active_and_canonical_id(&p, id);
            let i = check_review(&s, &expected)
                .and_then(|i| super::ready_command(&s, i).map(|_| i).map_err(String::from))
                .unwrap_or_else(|e| {
                    die(&format!(
                        "{display_label} exited with code {code}, result not recorded: {e}"
                    ))
                });
            let opts = workflow::OutcomeDetails {
                duration_ms: Some(duration_ms),
                output_tail,
                user_note: explicit_note.clone(),
                edited,
            };
            if workflow::set_outcome_with_details(&mut s, i, code as i64, opts) {
                s.save(&p);
            }
        }
        stepped = true;
        herdr::trigger_sync_async();

        let status_label = if code == 0 { "succeeded" } else { "failed" };
        eprintln!(
            "\nagent-clip: {display_label} {status_label} (exit {code}, {:.1}s)",
            duration_ms as f64 / 1000.0
        );

        if code != 0 || !group_mode {
            if code != 0 {
                exit(code);
            }
            return;
        }
    }
}

enum Confirm {
    Run,
    Edit,
    Skip,
    Quit,
}

fn confirm_on_tty(clip: &Clip, cmd: &str, no_cd: bool) -> Confirm {
    let display_label = clip.label_with_short();
    let project = safety::review_line(clip.project());
    let agent = safety::review_line(clip.agent());
    let note = safety::review_line(clip.note());
    let group = clip.group();
    let cwd = if no_cd {
        "(current directory, --no-cd)"
    } else {
        clip.cwd()
    };
    let report = safety::analyze(cmd);
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .unwrap_or_else(|e| die(&format!("run requires an interactive terminal: {e}")));

    let _ = writeln!(
        tty,
        "\n\x1b[1magent-clip {display_label}\x1b[0m [{project}] · agent: {agent}"
    );
    if let Some(g) = group {
        let _ = writeln!(tty, "  group: {}", safety::review_line(g));
    }
    if !cwd.is_empty() {
        let _ = writeln!(tty, "  dir:   {}", safety::review_line(cwd));
    }
    if !note.is_empty() {
        let _ = writeln!(tty, "  note:  {note}");
    }
    if report.risk != safety::RiskLevel::None {
        let color = if report.risk == safety::RiskLevel::Danger {
            "\x1b[31;1m"
        } else {
            "\x1b[33;1m"
        };
        let _ = writeln!(
            tty,
            "  {color}risk:  {} ({})\x1b[0m",
            report.risk.as_str().to_uppercase(),
            report.reasons.join(", ")
        );
    }
    if report.sensitive {
        let _ = writeln!(tty, "  \x1b[33mwarn:  command appears to contain a secret\x1b[0m");
    }
    let _ = writeln!(tty, "\x1b[2m────────────────────────────────────────────────\x1b[0m");
    for line in cmd.split('\n') {
        let _ = writeln!(tty, "  {}", safety::review_line(line));
    }
    let _ = writeln!(tty, "\x1b[2m────────────────────────────────────────────────\x1b[0m");
    let raw = terminal::RawMode::enter(&tty).unwrap_or_else(|e| die(&format!("cannot set terminal mode: {e}")));
    let _ = write!(tty, "[Enter] run · [e] edit · [s] skip · [q] cancel: ");
    let _ = tty.flush();
    let fd = tty.as_raw_fd();
    let mut input = [0u8; 1];
    while terminal::stop_signal().is_none() {
        match super::watch::readable([fd], Duration::from_millis(200)) {
            Ok([false]) => continue,
            Ok([true]) => match tty.read(&mut input) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                _ => break,
            },
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    // A cursor key starts with Escape. Its other bytes must not leak back
    // into the caller's line editor when it cancels this prompt.
    if input[0] == 0x1b {
        unsafe { libc::tcflush(fd, libc::TCIFLUSH) };
    }
    drop(raw);
    let _ = writeln!(tty);
    if let Some(signal) = terminal::stop_signal() {
        exit(128 + signal);
    }
    match input[0] {
        b'\r' | b'\n' | b'y' | b'Y' => Confirm::Run,
        b'e' | b'E' => Confirm::Edit,
        b's' | b'S' => Confirm::Skip,
        _ => Confirm::Quit,
    }
}

fn status_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

// A PTY can accept fewer bytes than were read. Forward the rest before
// accepting more input, unless the user is shutting down.
fn forward(to: &mut File, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() && terminal::stop_signal().is_none() {
        match to.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// Drain both pipes concurrently to avoid blocking a child that fills stderr
// while stdout is idle. Capture is independent of what the user sees.
fn capture_pipe(mut source: impl Read, mut output: impl Write) -> io::Result<String> {
    let mut capture = safety::Capture::default();
    let mut buf = [0; 8192];
    loop {
        match source.read(&mut buf) {
            Ok(0) => return Ok(capture.finish()),
            Ok(n) => {
                let _ = output.write_all(&buf[..n]);
                capture.push(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Runs `cmd` inside a real PTY attached to the current controlling terminal so interactive
/// programs (`sudo`, 2FA, logins, colors) behave identically to typing the command directly.
fn run_in_pty(cmd: &str, cwd: Option<&Path>, capture: bool) -> (i32, String) {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    let tty_fd = OpenOptions::new().read(true).write(true).open("/dev/tty").ok();

    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let has_tty = io::stdin().is_terminal()
        && tty_fd
            .as_ref()
            .is_some_and(|f| unsafe { libc::ioctl(f.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) == 0 });
    if !has_tty {
        // Non-TTY fallback (e.g. automated tests with --yes).
        let mut c = Command::new(&shell);
        c.args(["-c", cmd]);
        if let Some(dir) = cwd {
            c.current_dir(dir);
        }
        if capture {
            let mut child = c
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|e| die(&format!("cannot run command: {e}")));
            let stderr = child.stderr.take().unwrap();
            let err = std::thread::spawn(move || capture_pipe(stderr, io::stderr()));
            let out = capture_pipe(child.stdout.take().unwrap(), io::stdout());
            let err = err
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("stderr reader stopped")));
            let status = child
                .wait()
                .unwrap_or_else(|e| die(&format!("cannot collect command status: {e}")));
            let captured = match (out, err) {
                (Ok(mut stdout), Ok(stderr)) => {
                    if !stdout.is_empty() && !stdout.ends_with('\n') && !stderr.is_empty() {
                        stdout.push('\n');
                    }
                    stdout.push_str(&stderr);
                    safety::Capture::trim_tail(&mut stdout);
                    stdout
                }
                (Err(e), _) | (_, Err(e)) => {
                    eprintln!("agent-clip: cannot capture command output: {e}");
                    String::new()
                }
            };
            return (status_code(status), captured);
        }
        let status = c.status().unwrap_or_else(|e| die(&format!("cannot run command: {e}")));
        return (status_code(status), String::new());
    }

    let mut tty = tty_fd.unwrap();
    let tfd = tty.as_raw_fd();
    // Resolve PATH components before fork so a bare SHELL works without
    // allocating in the child. Relative entries are interpreted after chdir.
    let candidates: Vec<CString> = if shell.contains('/') {
        vec![CString::new(shell.as_str()).unwrap_or_else(|_| die("invalid shell"))]
    } else {
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        std::env::split_paths(&path)
            .filter_map(|dir| CString::new(dir.join(&shell).as_os_str().as_bytes()).ok())
            .collect()
    };
    let c_shell = CString::new(shell).unwrap_or_else(|_| die("invalid shell"));
    let c_flag = CString::new("-c").unwrap();
    let c_cmd = CString::new(cmd).unwrap_or_else(|_| die("invalid command"));
    let c_dir = cwd.map(|dir| CString::new(dir.as_os_str().as_bytes()).unwrap_or_else(|_| die("invalid directory")));
    let raw = terminal::RawMode::enter(&tty).unwrap_or_else(|e| die(&format!("cannot set terminal mode: {e}")));
    let mut orig_termios = raw.original_settings();
    let mut master: RawFd = -1;
    let pid = unsafe { libc::forkpty(&mut master, std::ptr::null_mut(), &mut orig_termios, &mut ws) };
    if pid < 0 {
        let error = io::Error::last_os_error();
        drop(raw);
        die(&format!("forkpty failed: {error}"));
    }
    if pid == 0 {
        // The directory may disappear between confirmation and fork. Never fall
        // through to the caller's working directory. Only use async-signal-safe calls.
        if c_dir
            .as_ref()
            .is_some_and(|dir| unsafe { libc::chdir(dir.as_ptr()) } != 0)
        {
            let message = b"agent-clip: cannot enter target directory\n";
            unsafe {
                libc::write(libc::STDERR_FILENO, message.as_ptr().cast(), message.len());
                libc::_exit(126);
            }
        }
        let argv = [c_shell.as_ptr(), c_flag.as_ptr(), c_cmd.as_ptr(), std::ptr::null()];
        for path in &candidates {
            unsafe { libc::execv(path.as_ptr(), argv.as_ptr()) };
        }
        let message = b"agent-clip: cannot start the configured shell\n";
        unsafe {
            libc::write(libc::STDERR_FILENO, message.as_ptr().cast(), message.len());
            libc::_exit(127);
        }
    }

    // SAFETY: only the parent owns the newly created PTY master.
    let mut peer = unsafe { File::from_raw_fd(master) };
    let prev_winch = unsafe { libc::signal(libc::SIGWINCH, handle_winch as libc::sighandler_t) };

    let mut captured = safety::Capture::default();
    let mut buf = [0u8; 4096];
    while terminal::stop_signal().is_none() {
        if WINCH_FLAG.swap(false, Ordering::Relaxed) {
            let mut nws: libc::winsize = unsafe { std::mem::zeroed() };
            if unsafe { libc::ioctl(tfd, libc::TIOCGWINSZ, &mut nws) == 0 } {
                unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &nws) };
            }
        }
        let [output_ready, input_ready] =
            match super::watch::readable([master, tfd], std::time::Duration::from_millis(100)) {
                Ok(ready) => ready,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
        if output_ready {
            let n = match peer.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let slice = &buf[..n];
            if forward(&mut tty, slice).is_err() {
                break;
            }
            if capture {
                captured.push(slice);
            }
        }
        if input_ready {
            let n = match tty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            if forward(&mut peer, &buf[..n]).is_err() {
                break;
            }
        }
    }
    if let Some(signal) = terminal::stop_signal() {
        unsafe { libc::kill(pid, signal) };
    }
    drop(peer);
    unsafe { libc::signal(libc::SIGWINCH, prev_winch) };
    drop(raw);

    let mut status: libc::c_int = 0;
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            die(&format!("cannot collect command status: {error}"));
        }
    }
    if let Some(signal) = terminal::stop_signal() {
        exit(128 + signal);
    }
    let code = status_code(std::process::ExitStatus::from_raw(status));

    (code, captured.finish())
}
