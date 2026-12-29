//! `agent-clip pick`: terminal picker, the TUI twin of the menu bar app's ⌘⇧C panel.
//!
//! Draws on /dev/tty so stdout stays free: by default the chosen command is printed there
//! (fzf style, `cmd=$(agent-clip pick)`). With `--to-pane` it is typed into a Herdr pane instead,
//! and `--keep` leaves the picker open afterwards so it can live in a docked split.

use super::{
    current_period, detect_project, die, file_stamp, format_clip_label, format_label_with_short, format_short_id,
    herdr, machine_label, parse, paths, period_yymm, py_strip, safety, terminal, try_lock, visible, waiters, watch,
    ClipRef, ReviewKey, Store, PROJECT,
};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const RESULTS: usize = 200;

// MARK: - Terminal

/// Raw mode plus the alternate screen on /dev/tty; both undone on drop.
struct Term {
    tty: File,
    _raw: terminal::RawMode,
}

impl Term {
    fn open() -> Term {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .unwrap_or_else(|e| die(&format!("pick needs a terminal: {e}")));
        let raw = terminal::RawMode::enter(&tty).unwrap_or_else(|e| die(&format!("cannot set terminal mode: {e}")));
        let mut t = Term { tty, _raw: raw };
        t.write("\x1b[?1049h\x1b[?25l");
        t
    }

    fn write(&mut self, s: &str) {
        let _ = self.tty.write_all(s.as_bytes());
        let _ = self.tty.flush();
    }

    /// Synchronized frame write (DEC mode 2026) to prevent mid-frame flicker on fast terminals.
    fn write_frame(&mut self, s: &str) {
        let _ = self.tty.write_all(b"\x1b[?2026h");
        let _ = self.tty.write_all(s.as_bytes());
        let _ = self.tty.write_all(b"\x1b[?2026l");
        let _ = self.tty.flush();
    }

    fn read_ready(&mut self) -> Vec<u8> {
        let mut buf = [0u8; 512];
        match self.tty.read(&mut buf) {
            Ok(0) => vec![3],
            Ok(n) => buf[..n].to_vec(),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Vec::new(),
            Err(_) => vec![3],
        }
    }

    fn size(&self) -> (usize, usize) {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        unsafe { libc::ioctl(self.tty.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) };
        (
            if ws.ws_col == 0 { 80 } else { ws.ws_col as usize },
            if ws.ws_row == 0 { 24 } else { ws.ws_row as usize },
        )
    }

    /// Bytes typed within `timeout`, or none.
    fn read(&mut self, timeout: Duration) -> Vec<u8> {
        match watch::readable([self.tty.as_raw_fd()], timeout) {
            Ok([true]) => self.read_ready(),
            Ok([false]) => Vec::new(),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Vec::new(),
            Err(_) => vec![3], // Leave raw mode on a permanent input error.
        }
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        self.write("\x1b[?25h\x1b[?1049l");
    }
}

#[derive(Debug, PartialEq)]
enum Key {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Tab,
    BackTab,
    Enter,
    AltEnter,
    Esc,
    Backspace,
    Ctrl(u8),
    Char(char),
}

fn parse_keys(b: &[u8]) -> Vec<Key> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        i += 1;
        match c {
            0x1b => match b.get(i) {
                Some(b'\r' | b'\n') => {
                    out.push(Key::AltEnter);
                    i += 1;
                }
                Some(b'[' | b'O') => {
                    let start = i + 1;
                    let mut j = start;
                    while j < b.len() && !(0x40..=0x7e).contains(&b[j]) {
                        j += 1;
                    }
                    if j >= b.len() {
                        break;
                    }
                    let key = match (&b[start..j], b[j]) {
                        (_, b'A') => Some(Key::Up),
                        (_, b'B') => Some(Key::Down),
                        (_, b'C') => Some(Key::Right),
                        (_, b'D') => Some(Key::Left),
                        (_, b'Z') => Some(Key::BackTab),
                        (b"5", b'~') => Some(Key::PageUp),
                        (b"6", b'~') => Some(Key::PageDown),
                        (b"13;3", b'u') => Some(Key::AltEnter),
                        (b"13", b'u') => Some(Key::Enter),
                        (b"27", b'u') => Some(Key::Esc),
                        _ => None,
                    };
                    out.extend(key);
                    i = j + 1;
                }
                _ => out.push(Key::Esc),
            },
            b'\r' | b'\n' => out.push(Key::Enter),
            b'\t' => out.push(Key::Tab),
            0x7f | 0x08 => out.push(Key::Backspace),
            c if c < 0x20 => out.push(Key::Ctrl(c + b'a' - 1)),
            _ => {
                let len = match c {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1,
                };
                let end = (i - 1 + len).min(b.len());
                if let Some(ch) = std::str::from_utf8(&b[i - 1..end]).ok().and_then(|s| s.chars().next()) {
                    out.push(Key::Char(ch));
                }
                i = end;
            }
        }
    }
    out
}

// MARK: - Model

struct Row {
    id: i64,
    key: ReviewKey,
    unavailable: bool,
    display_id: i64,
    period: Option<String>,
    machine: Option<String>,
    ts: f64,
    project: String,
    note: String,
    cmd: String,
    cwd: String,
    worktree: String,
    branch: String,
    agent: String,
    group: Option<String>,
    state: String,
    archived: bool,
    ready: bool,
    risk: safety::RiskLevel,
    risk_reason: String,
    sensitive: bool,
    waiting_agent: Option<String>,
    search_text: String,
}

impl Row {
    fn label(&self, cur_period: &str) -> String {
        let label = format_clip_label(self.display_id, self.period.as_deref(), cur_period);
        machine_label(self.machine.as_deref(), label)
    }

    fn short_id(&self) -> Option<String> {
        format_short_id(self.display_id, self.period.as_deref())
    }

    fn label_with_short(&self) -> String {
        let label = format_label_with_short(self.display_id, self.period.as_deref());
        machine_label(self.machine.as_deref(), label)
    }
}

/// Scores a single lowercase token against a lowercase haystack:
/// 2 = contiguous substring match, 1 = ordered fuzzy subsequence match, 0 = no match.
fn token_score(haystack: &str, token: &str) -> usize {
    if haystack.contains(token) {
        return 2;
    }
    let mut chars = haystack.chars();
    for tc in token.chars() {
        if !chars.any(|hc| hc == tc) {
            return 0;
        }
    }
    1
}

/// Multi-token fuzzy matcher: every whitespace-separated token must match.
fn match_score(haystack: &str, tokens: &[&str]) -> Option<usize> {
    let mut total = 0;
    for &t in tokens {
        let s = token_score(haystack, t);
        if s == 0 {
            return None;
        }
        total += s;
    }
    Some(total)
}

#[derive(Default)]
struct Picker {
    rows: Vec<Row>,
    current_period: String,
    home: Option<String>,
    scope: Option<String>,
    scopes: Vec<Option<String>>,
    query: String,
    show_archived: bool,
    items: Vec<usize>,
    sel: usize,
    top: usize,
    preview: bool,
    preview_top: usize,
    pending_by_project: HashMap<String, usize>,
    pending_total: usize,
    preview_cache: Option<(i64, usize, Vec<String>)>,
    next_deadline: Option<f64>,
}

impl Picker {
    #[cfg(test)]
    fn load(&mut self, s: &Store) {
        self.load_with_waiters(s, &HashMap::new());
    }

    fn load_with_waiters(&mut self, s: &Store, active_waiters: &HashMap<i64, waiters::WaiterInfo>) {
        let keep = self.items.get(self.sel).map(|&i| self.rows[i].id);
        let blockers = super::GroupBlockers::new(s);
        self.current_period = current_period();
        self.preview_cache = None;
        let now = super::now();
        self.next_deadline = s
            .clips()
            .filter_map(|(_, c)| c.expires_at)
            .chain(active_waiters.values().map(|w| w.deadline_at))
            .filter(|t| *t > now)
            .min_by(f64::total_cmp);
        self.pending_by_project.clear();
        self.pending_total = 0;
        self.rows = visible(s, self.show_archived, None)
            .into_iter()
            .rev()
            .map(|(_, c)| {
                let group = c.group().map(String::from);
                let ready = blockers.is_ready(c);
                let archived = c.archived();
                let state = c.state().to_string();
                let report = safety::analyze(c.cmd());
                let waiting_agent = active_waiters.get(&c.id()).map(|w| w.agent.clone());
                if !archived && state == "queued" && ready {
                    *self.pending_by_project.entry(c.project().to_string()).or_default() += 1;
                    self.pending_total += 1;
                }
                let period = c.period();
                let short_id = c.short_id();
                let mut search = String::with_capacity(
                    c.cmd().len() + c.note().len() + c.project().len() + c.cwd().len() + c.branch().len() + 32,
                );
                for part in [
                    c.cmd(),
                    c.note(),
                    c.project(),
                    c.cwd(),
                    c.branch(),
                    c.agent(),
                    group.as_deref().unwrap_or(""),
                    period.as_deref().unwrap_or(""),
                    short_id.as_deref().unwrap_or(""),
                    c.machine().unwrap_or(""),
                ] {
                    if !part.is_empty() {
                        search.push_str(&part.to_lowercase());
                        search.push(' ');
                    }
                }
                Row {
                    id: c.id(),
                    key: c.review_key(),
                    unavailable: c.available_command().is_err(),
                    display_id: c.display_id(),
                    period,
                    machine: c.machine().map(String::from),
                    ts: c.ts(),
                    project: c.project().to_string(),
                    note: c.note().to_string(),
                    cmd: c.cmd().to_string(),
                    cwd: c.cwd().to_string(),
                    worktree: c.worktree().to_string(),
                    branch: c.branch().to_string(),
                    agent: c.agent().to_string(),
                    group,
                    state,
                    archived,
                    ready,
                    risk: report.risk,
                    risk_reason: report.reasons.join(", "),
                    sensitive: report.sensitive || c.sensitive(),
                    waiting_agent,
                    search_text: search,
                }
            })
            .collect();
        // Pin actively waited-on clips first while preserving newest-first within each tier.
        self.rows.sort_by_key(|r| if r.waiting_agent.is_some() { 0 } else { 1 });
        let mut names: Vec<String> = self.home.iter().cloned().collect();
        for r in &self.rows {
            if !names.contains(&r.project) {
                names.push(r.project.clone());
            }
        }
        self.scopes = names.into_iter().map(Some).chain([None]).collect();
        if !self.scopes.contains(&self.scope) {
            self.scope = None;
        }
        self.refilter();
        if let Some(pos) = keep.and_then(|id| self.items.iter().position(|&i| self.rows[i].id == id)) {
            self.sel = pos;
        }
    }

    fn refilter(&mut self) {
        self.sel = 0;
        self.top = 0;
        let q = self.query.trim();
        // Typing 34, #34, 2026-11#34, or @2055 jumps straight to matching clip(s), in any project.
        if let Some(clip_ref) = ClipRef::parse(q) {
            let hits: Vec<usize> = match clip_ref {
                ClipRef::Canonical(id) => self
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.id == id)
                    .map(|(i, _)| i)
                    .collect(),
                ClipRef::PeriodDisplay(period, num) => self
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.display_id == num && r.period.as_deref() == Some(period.as_str()))
                    .map(|(i, _)| i)
                    .collect(),
                ClipRef::Machine(machine, period, num) => self
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| {
                        r.display_id == num
                            && r.machine.as_deref() == Some(machine.as_str())
                            && (period.is_none() || r.period == period)
                    })
                    .map(|(i, _)| i)
                    .collect(),
                ClipRef::DisplayOrCanonical(num) => {
                    let mut by_display: Vec<usize> = self
                        .rows
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.display_id == num)
                        .map(|(i, _)| i)
                        .collect();
                    if !by_display.is_empty() {
                        by_display.sort_by_key(|&i| (self.rows[i].archived, std::cmp::Reverse(self.rows[i].id)));
                        by_display
                    } else {
                        self.rows
                            .iter()
                            .enumerate()
                            .filter(|(_, r)| r.id == num)
                            .map(|(i, _)| i)
                            .collect()
                    }
                }
            };
            if !hits.is_empty() {
                self.items = hits;
                return;
            }
        }
        if q.is_empty() {
            self.items = self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| self.scope.as_ref().is_none_or(|s| &r.project == s))
                .map(|(i, _)| i)
                .take(RESULTS)
                .collect();
            return;
        }
        let lower = q.to_lowercase();
        let tokens: Vec<&str> = lower.split_whitespace().collect();
        let mut scored: Vec<(usize, usize)> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| self.scope.as_ref().is_none_or(|s| &r.project == s))
            .filter_map(|(i, r)| match_score(&r.search_text, &tokens).map(|score| (i, score)))
            .collect();
        // Higher match score first; stable sort preserves newest-first order on ties.
        scored.sort_by(|a, b| b.1.cmp(&a.1));
        self.items = scored.into_iter().map(|(i, _)| i).take(RESULTS).collect();
    }

    fn step_scope(&mut self, delta: isize) {
        let n = self.scopes.len() as isize;
        let i = self.scopes.iter().position(|s| *s == self.scope).unwrap_or(0) as isize;
        self.scope = self.scopes[((i + delta) % n + n) as usize % n as usize].clone();
        self.refilter();
    }

    fn pending(&self, scope: &Option<String>) -> usize {
        match scope {
            Some(s) => self.pending_by_project.get(s).copied().unwrap_or(0),
            None => self.pending_total,
        }
    }

    fn selected(&self) -> Option<&Row> {
        self.items.get(self.sel).map(|&i| &self.rows[i])
    }
}

// MARK: - Drawing

const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const ACCENT: &str = "\x1b[36m";
const SEL_BG: &str = "\x1b[48;5;237m";
const RESET: &str = "\x1b[0m";

/// Terminal column width for a Unicode scalar value (dependency-free approximation covering
/// combining/zero-width marks, CJK, fullwidth forms, and common emoji blocks).
fn char_width(c: char) -> usize {
    if c.is_control() {
        return 0;
    }
    let u = c as u32;
    if matches!(
        u,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xE0100..=0xE01EF
    ) {
        return 0;
    }
    if matches!(
        u,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// One display line: whitespace flattened, other controls escaped, cut to `width` display columns.
fn fit(s: &str, width: usize) -> String {
    let flat = safety::review_line(&s.replace(['\n', '\t'], " "));
    if display_width(&flat) <= width {
        return flat;
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    let limit = width - 1;
    for c in flat.chars() {
        let cw = char_width(c);
        if used + cw > limit {
            break;
        }
        out.push(c);
        used += cw;
    }
    out.push('…');
    out
}

fn age(ts: f64) -> String {
    let s = (super::now() - ts).max(0.0) as u64;
    match s {
        0..60 => "now".into(),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

/// Wrap instead of truncating. Render controls visibly so command text cannot alter the TUI.
fn wrap_lines(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in text.split('\n') {
        let printable = safety::review_line(line);
        if printable.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut used = 0;
        for c in printable.chars() {
            let cw = char_width(c);
            if !cur.is_empty() && used + cw > width {
                out.push(cur);
                cur = String::new();
                used = 0;
            }
            cur.push(c);
            used += cw;
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

fn preview_lines(r: &Row, width: usize) -> Vec<String> {
    let ref_line = match r.short_id() {
        Some(short) => format!("{short} (@{})", r.id),
        None => format!("@{}", r.id),
    };
    let mut details = format!(
        "Project: {}\nRef: {}\nStatus: {}{}\nQueued: {}\nDirectory: {}\nWorktree: {}\nBranch: {}\nAgent: {}",
        r.project,
        ref_line,
        r.state,
        if r.unavailable {
            " (expired or redacted)"
        } else if r.archived {
            " (archived)"
        } else if r.ready {
            ""
        } else {
            " (waiting for an earlier group step)"
        },
        super::local_mdhm(r.ts),
        r.cwd,
        r.worktree,
        r.branch,
        r.agent,
    );
    if let Some(machine) = &r.machine {
        details += &format!("\nMachine: {machine}");
    }
    if let Some(group) = &r.group {
        details += &format!("\nGroup: {group}");
    }
    if let Some(w) = &r.waiting_agent {
        details += &format!("\nWaiting: {w} is waiting for completion");
    }
    if r.risk != safety::RiskLevel::None {
        details += &format!("\nRisk: {} ({})", r.risk.as_str().to_uppercase(), r.risk_reason);
    }
    if r.sensitive {
        details += "\nSensitive: command appears to contain a secret";
    }
    if !r.note.is_empty() {
        details += &format!("\nNote: {}", r.note);
    }
    details += "\n\n^D done · ^F failed · ^R requeue · ^O jump · ^Z undo archive\n\n";
    details += &r.cmd;
    wrap_lines(&details, width)
}

fn draw_preview(t: &mut Term, p: &mut Picker, status: Option<&str>) {
    let (w, h) = t.size();
    let body = h.saturating_sub(2);
    let Some((row_id, row_label, width)) = p.selected().map(|r| (r.id, r.label_with_short(), w.saturating_sub(2)))
    else {
        p.preview = false;
        return;
    };
    let title = format!(" {row_label} · full command");
    let cache_hit = p
        .preview_cache
        .as_ref()
        .is_some_and(|(id, cached_w, _)| *id == row_id && *cached_w == width);
    if !cache_hit {
        let lines = preview_lines(p.selected().unwrap(), width);
        p.preview_cache = Some((row_id, width, lines));
    }
    let lines = &p.preview_cache.as_ref().unwrap().2;
    p.preview_top = p.preview_top.min(lines.len().saturating_sub(body));
    let mut out = format!("\x1b[H{BOLD}{}{RESET}\x1b[K\r\n", fit(&title, w));
    for i in 0..body {
        out += &format!(" {}\x1b[K\r\n", lines.get(p.preview_top + i).map_or("", String::as_str));
    }
    let footer = status.map(String::from).unwrap_or_else(|| {
        format!(
            "↑/↓ PgUp/PgDn scroll  ^P/esc back  ↩ select  ^y copy  {}/{}",
            (p.preview_top + body).min(lines.len()),
            lines.len()
        )
    });
    out += &format!("{DIM}{}{RESET}\x1b[K", fit(&footer, w));
    t.write_frame(&out);
}

fn draw(t: &mut Term, p: &mut Picker, hints: &str, status: Option<&str>) {
    if p.preview && p.selected().is_some() {
        draw_preview(t, p, status);
        return;
    }
    let (w, h) = t.size();
    let mut out = String::from("\x1b[H");
    let line = |s: &str, out: &mut String| {
        out.push_str(s);
        out.push_str("\x1b[0m\x1b[K\r\n");
    };

    let archived_tag = if p.show_archived {
        format!(" {ACCENT}[+archived]{RESET}")
    } else {
        String::new()
    };
    let search = if p.query.is_empty() {
        match period_yymm(&p.current_period) {
            Some(yymm) => format!("{DIM}search, #id, or {yymm}-id{RESET}"),
            None => format!("{DIM}search, or #id{RESET}"),
        }
    } else {
        fit(&p.query, w.saturating_sub(if p.show_archived { 16 } else { 4 }))
    };
    line(
        &format!(" {ACCENT}❯{RESET} {search}\x1b[7m \x1b[27m{archived_tag}"),
        &mut out,
    );

    // Tab strip; if it overflows, drop tabs from the left until the current one fits.
    let tabs: Vec<(String, bool)> = p
        .scopes
        .iter()
        .map(|s| {
            let name = safety::review_line(s.as_deref().unwrap_or("All"));
            let n = p.pending(s);
            let label = if n > 0 {
                format!(" {name} {n} ")
            } else {
                format!(" {name} ")
            };
            (label, *s == p.scope)
        })
        .collect();
    let cur = tabs.iter().position(|t| t.1).unwrap_or(0);
    let mut first = 0;
    let width_of = |a: usize, b: usize| tabs[a..=b].iter().map(|t| display_width(&t.0) + 1).sum::<usize>();
    while first < cur && width_of(first, cur) > w {
        first += 1;
    }
    // ‹ and › mark tabs scrolled out of view on either side.
    let mut strip = String::from(if first > 0 { "‹" } else { " " });
    let mut used = 1;
    for (k, (label, on)) in tabs.iter().enumerate().skip(first) {
        let n = display_width(label);
        if used + n + 2 > w && k + 1 < tabs.len() || used + n > w {
            strip += &format!("{DIM}›{RESET}");
            break;
        }
        if *on {
            strip += &format!("{BOLD}\x1b[7m{ACCENT}{label}{RESET}");
        } else {
            strip += &format!("{DIM}{label}{RESET}");
        }
        strip.push(' ');
        used += n + 1;
    }
    line(&strip, &mut out);
    line(&format!("{DIM}{}", "─".repeat(w)), &mut out);

    let body = h.saturating_sub(4);
    let per_page = (body / 2).max(1);
    if p.sel < p.top {
        p.top = p.sel;
    } else if p.sel >= p.top + per_page {
        p.top = p.sel + 1 - per_page;
    }
    let mut drawn = 0;
    if p.items.is_empty() {
        let what = match &p.scope {
            _ if !p.query.trim().is_empty() => "no matches".to_string(),
            Some(s) => format!("nothing queued for {}", safety::review_line(s)),
            None => "nothing queued".to_string(),
        };
        line(&format!("  {DIM}{what}"), &mut out);
        drawn = 1;
    }
    for (k, &ri) in p.items.iter().enumerate().skip(p.top).take(per_page) {
        let r = &p.rows[ri];
        let on = k == p.sel;
        let (bg, bar) = if on {
            (SEL_BG, format!("{ACCENT}▌{RESET}{SEL_BG}"))
        } else {
            ("", " ".to_string())
        };
        let id = format!("#{}", r.display_id);
        let lines: Vec<&str> = py_strip(&r.cmd).lines().collect();
        let mut cmd = lines.first().copied().unwrap_or("").to_string();
        if lines.len() > 1 {
            cmd += " …";
        }
        let cmd = fit(&cmd, w.saturating_sub(8));
        let pad = |s: &str, used: usize| format!("{s}{}", " ".repeat(w.saturating_sub(used)));
        let a_used = 1 + 6 + display_width(&cmd);
        line(&format!("{bar}{DIM}{id:>5}{RESET}{bg} {}", pad(&cmd, a_used)), &mut out);

        let mut meta = Vec::new();
        if let Some(period) = &r.period {
            if period != &p.current_period {
                meta.push(r.short_id().unwrap_or_else(|| period.clone()));
            }
        }
        if let Some(machine) = &r.machine {
            meta.push(format!("on {machine}"));
        }
        if p.scope.is_none() {
            meta.push(r.project.clone());
        }
        if !r.note.is_empty() {
            meta.push(r.note.clone());
        }
        if !r.cwd.is_empty() {
            meta.push(r.cwd.clone());
        }
        if !r.branch.is_empty() {
            meta.push(r.branch.clone());
        }
        if let Some(w) = &r.waiting_agent {
            meta.push(format!("⏳ {w} waiting"));
        }
        if r.risk == safety::RiskLevel::Danger {
            meta.push(format!("DANGER: {}", r.risk_reason));
        } else if r.risk == safety::RiskLevel::Caution {
            meta.push(format!("caution: {}", r.risk_reason));
        }
        if r.sensitive {
            meta.push("secret".into());
        }
        if r.archived {
            meta.push("archived".into());
        }
        meta.push(r.state.clone());
        if let Some(group) = &r.group {
            meta.push(format!("{group}{}", if r.ready { "" } else { " · waiting" }));
        }
        meta.push(age(r.ts));
        let dot = if r.archived {
            "x"
        } else {
            match r.state.as_str() {
                "queued" => "●",
                "succeeded" => "✓",
                "failed" => "!",
                _ => "→",
            }
        };
        let meta = fit(&meta.join(" · "), w.saturating_sub(10));
        let b_used = 1 + 6 + 2 + display_width(&meta);
        let dot_color = if !r.archived && r.state == "queued" {
            ACCENT
        } else {
            DIM
        };
        line(
            &format!("{bar}      {dot_color}{dot}{RESET}{bg} {DIM}{}", pad(&meta, b_used)),
            &mut out,
        );
        drawn += 2;
    }
    for _ in drawn..body {
        line("", &mut out);
    }
    let footer = match status {
        Some(s) => format!("{ACCENT}{}", fit(s, w)),
        None => format!("{DIM}{}", fit(hints, w)),
    };
    out += &format!("{footer}\x1b[0m\x1b[K");
    t.write_frame(&out);
}

// MARK: - Actions

/// Mutation follows successful delivery. Keeping the lock across this short handoff prevents
/// a replacement from being marked delivered with an older version of its command.
fn deliver_in_store(
    s: &mut Store,
    key: ReviewKey,
    kind: &str,
    send: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    let i = s.reviewed_index(key)?;
    let command = super::ready_command(s, i)?;
    if kind == "inserted" {
        s.clip(i).require_local()?;
    }
    send(command)?;
    s.record_delivery(i, kind);
    Ok(())
}

fn deliver(key: ReviewKey, kind: &str, send: impl FnOnce(&str) -> Result<(), String>) -> Result<(), String> {
    {
        let p = paths();
        let _lock = try_lock(&p)?;
        let mut s = Store::try_load_active_and_canonical_id(&p, key.id)?;
        deliver_in_store(&mut s, key, kind, send)?;
        s.try_save(&p)
            .map_err(|e| format!("delivered @{}, but could not record it: {e}", key.id))?;
    }
    herdr::trigger_sync_async();
    Ok(())
}

fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut child = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("pbcopy: {e}"))?;
    let write = child.stdin.take().unwrap().write_all(text.as_bytes());
    let result = child.wait().map_err(|e| format!("pbcopy: {e}"))?;
    write.map_err(|e| format!("pbcopy: {e}"))?;
    if result.success() {
        Ok(())
    } else {
        Err("pbcopy failed".into())
    }
}

fn update_clip(key: ReviewKey, action: &str) -> Result<(), String> {
    let changed = {
        let p = paths();
        let _lock = try_lock(&p)?;
        let mut s = Store::try_load_active_and_canonical_id(&p, key.id)?;
        let i = s.reviewed_index(key)?;
        match action {
            "done" | "failed" => {
                super::ready_command(&s, i)?;
            }
            _ => {}
        }
        let changed = match action {
            "archive" => super::workflow::archive_clip(&mut s, i),
            "restore" => super::workflow::restore_clip(&mut s, i),
            "requeue" => super::workflow::requeue_clip(&mut s, i)?,
            "done" => super::workflow::set_outcome(&mut s, i, 0),
            "failed" => super::workflow::set_outcome(&mut s, i, 1),
            _ => false,
        };
        if changed {
            s.try_save(&p)?;
        }
        changed
    };
    if changed {
        herdr::trigger_sync_async();
    }
    Ok(())
}

fn reload_picker(p: &super::Paths, pk: &mut Picker, status: &mut Option<(String, Instant)>) {
    let res = if pk.show_archived {
        Store::try_load(p)
    } else {
        Store::try_load_active(p)
    };
    let active_waiters = waiters::active_waiters(&p.dir);
    match res {
        Ok(s) => pk.load_with_waiters(&s, &active_waiters),
        Err(e) => *status = Some((e, Instant::now())),
    }
}

// MARK: - Command

pub fn cmd_pick(args: &[String]) {
    let a = parse(
        args,
        &[
            PROJECT,
            ("", "cwd", true),
            ("", "to-pane", true),
            ("", "keep", false),
            ("", "herdr", false),
            ("", "with-token", false),
        ],
        false,
    );
    a.max_pos(0);
    let with_token = a.flag("with-token");
    let (ctx_pane, ctx_cwd) = if a.flag("herdr") {
        herdr::context()
    } else {
        (None, None)
    };
    // Run from the target pane's folder so herdr files the docked panel under that project.
    if let Some(dir) = &ctx_cwd {
        let _ = std::env::set_current_dir(dir);
    }
    let to_pane = a.val("to-pane").map(String::from).or(ctx_pane);
    let keep = a.flag("keep") && to_pane.is_some();
    let home = a.val("project").map(String::from).or_else(|| {
        let cwd = a
            .val("cwd")
            .map(PathBuf::from)
            .or(ctx_cwd)
            .or_else(|| std::env::current_dir().ok())?;
        Some(detect_project(&cwd))
    });

    let p = paths();
    let waiters_dir = waiters::waiters_dir(&p.dir);
    let stamp = || (file_stamp(&p.store), file_stamp(&waiters_dir));
    let mut seen = stamp();
    let s = Store::load_active(&p);
    let active_waiters = waiters::active_waiters(&p.dir);
    let mut pk = Picker {
        home: home.clone(),
        ..Picker::default()
    };
    pk.load_with_waiters(&s, &active_waiters);
    // Open on this folder's project when it has anything queued, otherwise on All.
    if home.as_ref().is_some_and(|h| pk.rows.iter().any(|r| &r.project == h)) {
        pk.scope = home;
        pk.refilter();
    }

    let enter = if to_pane.is_some() { "↩ insert" } else { "↩ select" };
    let close = if keep { "^c close" } else { "esc close" };
    let hints = format!("{enter}  ^p preview  ^x archive  ^a archived  ^z undo  ^y copy  tab project  {close}");

    let mut term = Term::open();
    // Some macOS PTYs reject EVFILT_READ on /dev/tty. If either registration
    // fails, poll the terminal and both stamps instead of waiting on a partial set.
    let mut watcher = watch::StoreWatch::new(&p.dir, &p.store)
        .and_then(|mut w| {
            w.add_read_fd(term.tty.as_raw_fd())?;
            w.watch_waiters(&waiters_dir)?;
            let _ = w.add_signal(libc::SIGWINCH);
            // A signal arriving between the stop check and kevent must also
            // wake an idle picker without introducing a polling interval.
            for signal in terminal::STOP_SIGNALS {
                w.add_signal(signal)?;
            }
            Ok(w)
        })
        .ok();
    let mut size = term.size();
    let mut status: Option<(String, Instant)> = None;
    let mut chosen: Option<ReviewKey> = None;
    let mut delivered = false;
    let mut last_archived: Option<(ReviewKey, String)> = None;
    let mut dirty = true;

    'run: loop {
        if terminal::stop_signal().is_some() {
            break;
        }
        // Reload before drawing, never between drawing and acting on a key.
        let current = stamp();
        if current != seen || pk.next_deadline.is_some_and(|t| super::now() >= t) {
            seen = current;
            pk.next_deadline = None;
            reload_picker(&p, &mut pk, &mut status);
            dirty = true;
        }
        if status
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(3))
        {
            status = None;
            dirty = true;
        }
        if dirty {
            draw(&mut term, &mut pk, &hints, status.as_ref().map(|(s, _)| s.as_str()));
            dirty = false;
        }
        let status_wait = status
            .as_ref()
            .map(|(_, at)| Duration::from_secs(3).saturating_sub(at.elapsed()));
        let wait = status_wait
            .into_iter()
            .chain(
                pk.next_deadline
                    .and_then(|t| Duration::try_from_secs_f64((t - super::now()).max(0.0)).ok()),
            )
            .min();
        let bytes = if let Some(w) = watcher.as_mut() {
            match w.wait(wait) {
                Ok(ev) if ev.tty => term.read_ready(),
                Ok(_) => Vec::new(),
                Err(_) => {
                    watcher = None;
                    Vec::new()
                }
            }
        } else {
            let tick = Duration::from_millis(400);
            term.read(wait.unwrap_or(tick).min(tick))
        };
        if term.size() != size {
            size = term.size();
            dirty = true;
        }
        if bytes.is_empty() || terminal::stop_signal().is_some() {
            continue;
        }
        dirty = true;
        for key in parse_keys(&bytes) {
            let sel = pk.selected().map(|r| (r.key, r.archived, r.label(&pk.current_period)));
            match key {
                Key::Ctrl(b'c') => break 'run,
                Key::Ctrl(b'a') => {
                    pk.show_archived = !pk.show_archived;
                    reload_picker(&p, &mut pk, &mut status);
                    status = Some((
                        if pk.show_archived {
                            "showing archived clips (^a to hide)".into()
                        } else {
                            "hiding archived clips".into()
                        },
                        Instant::now(),
                    ));
                }
                Key::Ctrl(b'p') => {
                    if sel.is_some() {
                        pk.preview = !pk.preview;
                        pk.preview_top = 0;
                    }
                }
                Key::Char(' ') if pk.query.is_empty() && !pk.preview => {
                    if sel.is_some() {
                        pk.preview = true;
                        pk.preview_top = 0;
                    }
                }
                Key::Esc if pk.preview => pk.preview = false,
                Key::Esc if !keep => break 'run,
                Key::Esc => {
                    pk.query.clear();
                    pk.refilter();
                }
                Key::Up if pk.preview => pk.preview_top = pk.preview_top.saturating_sub(1),
                Key::Down | Key::Ctrl(b'n') if pk.preview => pk.preview_top = pk.preview_top.saturating_add(1),
                Key::PageUp if pk.preview => pk.preview_top = pk.preview_top.saturating_sub(size.1.saturating_sub(2)),
                Key::PageDown if pk.preview => pk.preview_top = pk.preview_top.saturating_add(size.1.saturating_sub(2)),
                Key::Up => pk.sel = pk.sel.saturating_sub(1),
                Key::Down | Key::Ctrl(b'n') => pk.sel = (pk.sel + 1).min(pk.items.len().saturating_sub(1)),
                Key::PageUp => pk.sel = pk.sel.saturating_sub(10),
                Key::PageDown => pk.sel = (pk.sel + 10).min(pk.items.len().saturating_sub(1)),
                Key::Tab => {
                    pk.preview = false;
                    pk.step_scope(1);
                }
                Key::BackTab => {
                    pk.preview = false;
                    pk.step_scope(-1);
                }
                Key::Right if pk.query.is_empty() => pk.step_scope(1),
                Key::Left if pk.query.is_empty() => pk.step_scope(-1),
                Key::Backspace => {
                    pk.query.pop();
                    pk.refilter();
                }
                Key::Ctrl(b'u') => {
                    pk.query.clear();
                    pk.refilter();
                }
                Key::Ctrl(b'w') => {
                    let t = pk.query.trim_end().len();
                    let cut = pk.query[..t].rfind(' ').map_or(0, |i| i + 1);
                    pk.query.truncate(cut);
                    pk.refilter();
                }
                Key::Char(c) if !pk.preview => {
                    pk.query.push(c);
                    pk.refilter();
                }
                Key::AltEnter | Key::Ctrl(b'x') => {
                    if let Some((review, is_archived, label)) = sel {
                        if is_archived {
                            let result = update_clip(review, "restore");
                            status = Some((
                                result.map_or_else(|e| e, |_| format!("restored {label}")),
                                Instant::now(),
                            ));
                        } else {
                            let result = update_clip(review, "archive");
                            if result.is_ok() {
                                last_archived = Some((review, label.clone()));
                                pk.preview = false;
                            }
                            status = Some((
                                result.map_or_else(|e| e, |_| format!("archived {label}; ^z restores it")),
                                Instant::now(),
                            ));
                        }
                    }
                }
                Key::Ctrl(b'z') => {
                    let target = last_archived
                        .clone()
                        .or_else(|| sel.and_then(|(review, arch, label)| arch.then_some((review, label))));
                    if let Some((review, label)) = target {
                        let result = update_clip(review, "restore");
                        if result.is_ok() && last_archived.as_ref().is_some_and(|(lid, _)| *lid == review) {
                            last_archived = None;
                        }
                        status = Some((
                            result.map_or_else(|e| e, |_| format!("restored {label}")),
                            Instant::now(),
                        ));
                    }
                }
                Key::Ctrl(key @ (b'd' | b'f' | b'r')) => {
                    if let Some((review, _, label)) = sel {
                        let action = match key {
                            b'd' => "done",
                            b'f' => "failed",
                            _ => "requeue",
                        };
                        let result = update_clip(review, action);
                        status = Some((
                            result.map_or_else(|e| e, |_| format!("{label}: {action}")),
                            Instant::now(),
                        ));
                    }
                }
                Key::Ctrl(b'o') => {
                    if let Some((review, _, label)) = sel {
                        let res = Store::try_load_for_canonical_id(&p, review.id).and_then(|st| {
                            let i = st.reviewed_index(review)?;
                            herdr::focus_any_detailed(&st.value(i)).map(|o| o.summary())
                        });
                        status = Some((
                            res.map_or_else(|e| e, |which| format!("focused {label} ({which})")),
                            Instant::now(),
                        ));
                    }
                }
                Key::Ctrl(b'y') => {
                    if let Some((review, _, label)) = sel {
                        match deliver(review, "copied", copy_to_clipboard) {
                            Ok(()) => {
                                delivered = true;
                                if !keep {
                                    break 'run;
                                }
                                status = Some((format!("copied {label}"), Instant::now()));
                            }
                            Err(e) => status = Some((e, Instant::now())),
                        }
                    }
                }
                Key::Enter => {
                    let Some((review, _, label)) = sel else { continue };
                    match &to_pane {
                        None => {
                            chosen = Some(review);
                            break 'run;
                        }
                        Some(pane) => match deliver(review, "inserted", |text| herdr::send(pane, text)) {
                            Ok(()) if keep => status = Some((format!("inserted {label} into {pane}"), Instant::now())),
                            Ok(()) => break 'run,
                            Err(e) => status = Some((e, Instant::now())),
                        },
                    }
                }
                _ => {}
            }
        }
    }
    drop(term);
    if let Some(signal) = terminal::stop_signal() {
        std::process::exit(128 + signal);
    }
    match chosen {
        Some(review) => {
            // The locked delivery checks this exact token before writing stdout.
            if let Err(e) = deliver(review, "inserted", |text| {
                let ReviewKey { id, revision: rev } = review;
                let mut out = io::stdout().lock();
                let payload = if with_token {
                    format!("{id}:{rev}\n{text}\n")
                } else {
                    format!("{text}\n")
                };
                out.write_all(payload.as_bytes())
                    .and_then(|_| out.flush())
                    .map_err(|e| format!("cannot print command: {e}"))
            }) {
                die(&e);
            }
        }
        None if to_pane.is_none() && !delivered => std::process::exit(1),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn store(values: &[Value]) -> Store {
        Store {
            entries: values
                .iter()
                .map(|v| {
                    let clip: super::super::Clip = serde_json::from_value(v.clone()).unwrap();
                    super::super::Entry {
                        raw: v.to_string(),
                        id: clip.id,
                        display_id: clip.display_id,
                        period: clip.period.clone(),
                        ts: clip.ts,
                        remote: false,
                        clip: Some(clip),
                    }
                })
                .collect(),
            ends_with_newline: true,
        }
    }

    #[test]
    fn keys() {
        assert_eq!(
            parse_keys(b"\x1b[A\x1b[B\x1b\r\x1b[Z\t\r\x7fa\xc3\xa9\x15\x1b"),
            vec![
                Key::Up,
                Key::Down,
                Key::AltEnter,
                Key::BackTab,
                Key::Tab,
                Key::Enter,
                Key::Backspace,
                Key::Char('a'),
                Key::Char('é'),
                Key::Ctrl(b'u'),
                Key::Esc,
            ]
        );
        assert_eq!(parse_keys(b"\x1b[13;3u\x1bOD"), vec![Key::AltEnter, Key::Left]);
    }

    #[test]
    fn fits() {
        assert_eq!(fit("a\tb", 10), "a b");
        assert_eq!(fit("a\u{202E}b", 20), r"a\u{202e}b");
        assert_eq!(wrap_lines("x\u{200F}y\nz", 20), [r"x\u{200f}y", "z"]);
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("📋 hello", 5), "📋 h…");
        assert!(display_width(&fit("📋📋📋", 4)) <= 4);
        assert!(wrap_lines("📋 hello 世界!", 5)
            .iter()
            .all(|line| display_width(line) <= 5));
    }

    #[test]
    fn pending_count_excludes_blocked_group_steps() {
        let mut s = store(&[
            json!({"id": 1, "cmd": "first", "project": "demo", "cwd": "/tmp", "group": "setup", "status": "queued"}),
            json!({"id": 2, "cmd": "second", "project": "demo", "cwd": "/tmp", "group": "setup", "status": "queued"}),
        ]);
        let mut p = Picker::default();
        p.load(&s);
        assert_eq!(p.pending(&Some("demo".into())), 1);
        assert_eq!(p.pending(&None), 1);
        s.modify(0, |o| {
            o.insert("status".into(), json!("succeeded"));
        });
        p.load(&s);
        assert_eq!(p.pending(&Some("demo".into())), 1);
        s.modify(1, |o| {
            o.insert("status".into(), json!("copied"));
        });
        p.load(&s);
        assert_eq!(p.pending(&Some("demo".into())), 0);
    }

    #[test]
    fn selection_survives_new_arrivals() {
        let mut p = Picker::default();
        let mut values: Vec<Value> = (1..=3).map(|id| json!({"id": id, "project": "demo"})).collect();
        p.load(&store(&values));
        p.sel = 1;
        assert_eq!(p.selected().unwrap().id, 2);
        values.push(json!({"id": 4, "project": "demo"}));
        p.load(&store(&values));
        assert_eq!(p.selected().unwrap().id, 2);
    }

    #[test]
    fn preview_wraps_entire_script_and_renders_controls_visibly() {
        let command = format!("printf '\x1b[31m'\n{}\nlast line", "long command ".repeat(20));
        let s = store(&[json!({
            "id": 1, "cmd": command, "cwd": "/repo/feature", "worktree": "/repo/feature",
            "branch": "feature", "agent": "codex", "group": "setup", "note": "check it"
        })]);
        let mut p = Picker::default();
        p.load(&s);
        let lines = preview_lines(p.selected().unwrap(), 40);
        assert!(lines.iter().all(|line| line.chars().count() <= 40));
        let full = lines.join("\n");
        assert!(full.contains("Directory: /repo/feature"));
        assert!(full.contains("Agent: codex"));
        assert!(full.contains("Group: setup"));
        assert!(full.ends_with("last line"));
        assert!(!full.contains('\x1b'));
        let command_lines = wrap_lines(&command, 40);
        assert_eq!(
            command_lines.concat(),
            command.replace('\x1b', "\\u{1b}").replace('\n', "")
        );
    }

    #[test]
    fn failed_delivery_keeps_pending_state_and_history() {
        let mut s = store(&[json!({"id": 1, "cmd": "echo ready", "copies": [], "status": "queued"})]);
        let before = s.value(0);
        let result = deliver_in_store(&mut s, ReviewKey { id: 1, revision: 0 }, "inserted", |_| {
            Err("pane closed".into())
        });
        assert_eq!(result, Err("pane closed".into()));
        assert_eq!(s.value(0), before);
        deliver_in_store(&mut s, ReviewKey { id: 1, revision: 0 }, "inserted", |cmd| {
            assert_eq!(cmd, "echo ready");
            Ok(())
        })
        .unwrap();
        assert_eq!(s.clip(0).state(), "inserted");
        assert_eq!(s.clip(0).copies(), 1);
    }

    #[test]
    fn replacement_cannot_be_delivered_under_the_original_token() {
        let mut s = store(&[json!({"id": 7, "cmd": "original", "revision": 4})]);
        let mut picker = Picker::default();
        picker.load(&s);
        let key = picker.rows[0].key;
        super::super::workflow::replace_clip(&mut s, 0, "replacement", None).unwrap();
        let result = deliver_in_store(&mut s, key, "inserted", |_| panic!("stale selection was delivered"));
        assert!(result.unwrap_err().contains("changed"));
        assert_eq!(s.clip(0).copies(), 0);
        assert_eq!(s.clip(0).revision(), 5);
    }

    #[test]
    fn delivery_rechecks_group_order_and_archive() {
        let mut s = store(&[
            json!({"id": 1, "cmd": "first", "project": "demo", "cwd": "/tmp", "group": "setup"}),
            json!({"id": 2, "cmd": "second", "project": "demo", "cwd": "/tmp", "group": "setup"}),
        ]);
        assert!(
            deliver_in_store(&mut s, ReviewKey { id: 2, revision: 0 }, "copied", |_| panic!(
                "must not deliver blocked step"
            ))
            .is_err()
        );
        s.modify(0, |o| {
            o.insert("status".into(), json!("succeeded"));
        });
        deliver_in_store(&mut s, ReviewKey { id: 2, revision: 0 }, "copied", |_| Ok(())).unwrap();
        s.modify(1, |o| {
            o.insert("archived".into(), json!(true));
        });
        assert!(
            deliver_in_store(&mut s, ReviewKey { id: 2, revision: 0 }, "copied", |_| panic!(
                "must not deliver archived clip"
            ))
            .is_err()
        );
    }

    #[test]
    fn multi_token_fuzzy_and_group_search() {
        let s = store(&[
            json!({"id": 1, "cmd": "docker compose exec web python manage.py migrate", "project": "app", "group": "db-setup"}),
            json!({"id": 2, "cmd": "npm test", "project": "app"}),
        ]);
        let mut p = Picker::default();
        p.load(&s);
        p.query = "docker migrate".into();
        p.refilter();
        assert_eq!(p.selected().map(|r| r.id), Some(1));

        p.query = "db-setup".into();
        p.refilter();
        assert_eq!(p.selected().map(|r| r.id), Some(1));

        p.query = "dkr mgrt".into();
        p.refilter();
        assert_eq!(p.selected().map(|r| r.id), Some(1));
    }

    #[test]
    fn picker_search_handles_display_period_and_canonical_ids() {
        let cur = current_period();
        let s = store(&[
            json!({"id": 500, "display_id": 1, "period": "2026-01", "cmd": "echo jan", "project": "app"}),
            json!({"id": 600, "display_id": 1, "period": cur, "cmd": "echo now", "project": "app"}),
        ]);
        let mut p = Picker::default();
        p.load(&s);

        p.query = "#1".into();
        p.refilter();
        assert_eq!(
            p.items.iter().map(|&i| p.rows[i].id).collect::<Vec<_>>(),
            vec![600, 500]
        );

        p.query = "@500".into();
        p.refilter();
        assert_eq!(p.items.iter().map(|&i| p.rows[i].id).collect::<Vec<_>>(), vec![500]);

        p.query = "2601-1".into();
        p.refilter();
        assert_eq!(p.items.iter().map(|&i| p.rows[i].id).collect::<Vec<_>>(), vec![500]);

        p.query = "2026-01#1".into();
        p.refilter();
        assert_eq!(p.items.iter().map(|&i| p.rows[i].id).collect::<Vec<_>>(), vec![500]);

        p.query = "600".into();
        p.refilter();
        assert_eq!(p.items.iter().map(|&i| p.rows[i].id).collect::<Vec<_>>(), vec![600]);

        let lines = preview_lines(p.selected().unwrap(), 80);
        let expected_short = format_short_id(1, Some(&cur)).unwrap();
        assert!(lines.join("\n").contains(&format!("Ref: {expected_short} (@600)")));
    }
}
