//! Zero-dependency static command safety analyzer, secret detector/scrubber,
//! paste-injection checker, and TTL duration parser.

use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskLevel {
    None,
    Caution,
    Danger,
}

impl RiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            RiskLevel::None => "none",
            RiskLevel::Caution => "caution",
            RiskLevel::Danger => "danger",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SafetyReport {
    pub risk: RiskLevel,
    pub reasons: Vec<&'static str>,
    pub sensitive: bool,
    pub control_chars: bool,
}

impl SafetyReport {
    pub fn to_json(&self) -> Value {
        json!({
            "level": self.risk.as_str(),
            "reasons": self.reasons,
            "sensitive": self.sensitive,
            "control_chars": self.control_chars,
        })
    }
}

pub fn analyze(cmd: &str) -> SafetyReport {
    let lower = cmd.to_lowercase();
    let mut risk = RiskLevel::None;
    let mut reasons: Vec<&'static str> = Vec::new();

    let mut add = |level: RiskLevel, reason: &'static str| {
        if level > risk {
            risk = level;
        }
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    };

    // Destructive patterns
    if has_rm_rf(&lower) {
        add(RiskLevel::Danger, "rm -rf");
    }
    if contains_git_force_push(&lower) {
        add(RiskLevel::Danger, "git force push");
    }
    if lower.contains("git reset --hard") {
        add(RiskLevel::Danger, "git reset --hard");
    }
    if lower.contains("git clean") && (lower.contains(" -f") || lower.contains(" --force")) {
        add(RiskLevel::Danger, "git clean -f");
    }
    if lower.contains("drop table") || lower.contains("drop database") || lower.contains("truncate table") {
        add(RiskLevel::Danger, "destructive SQL");
    }
    if lower.contains("kubectl delete") {
        add(RiskLevel::Danger, "kubectl delete");
    }
    if lower.contains("terraform destroy") {
        add(RiskLevel::Danger, "terraform destroy");
    }
    if lower.contains("dd if=") || lower.contains("mkfs.") || lower.contains("mkfs ") {
        add(RiskLevel::Danger, "raw disk write");
    }
    if lower.contains("chmod") && lower.contains("777") {
        add(RiskLevel::Danger, "chmod 777");
    }
    if cmd.contains(":(){") {
        add(RiskLevel::Danger, "fork bomb");
    }

    // Privileged / remote-exec patterns
    if has_word(&lower, "sudo") {
        add(RiskLevel::Caution, "sudo");
    }
    if has_pipe_to_shell(&lower) {
        add(RiskLevel::Caution, "pipe to shell");
    }
    if lower.contains("chown -r") || lower.contains("chown -rf") {
        add(RiskLevel::Caution, "recursive chown");
    }
    if has_word(&lower, "eval") {
        add(RiskLevel::Caution, "eval");
    }

    let sensitive = has_secret(cmd);
    let control_chars = has_suspicious_controls(cmd);
    if control_chars {
        add(RiskLevel::Caution, "control or bidi chars");
    }

    SafetyReport {
        risk,
        reasons,
        sensitive,
        control_chars,
    }
}

fn has_word(lower: &str, word: &str) -> bool {
    for (idx, _) in lower.match_indices(word) {
        let before_ok = idx == 0
            || !lower[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '/');
        let after = idx + word.len();
        let after_ok = after == lower.len()
            || !lower[after..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-');
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn has_rm_rf(lower: &str) -> bool {
    for line in lower.split(['\n', ';', '&', '|']) {
        let toks: Vec<&str> = line.split_whitespace().collect();
        for (i, &tok) in toks.iter().enumerate() {
            if tok == "rm" {
                let mut has_r = false;
                let mut has_f = false;
                for &arg in &toks[i + 1..] {
                    if !arg.starts_with('-') || arg == "--" {
                        break;
                    }
                    if arg == "--recursive" {
                        has_r = true;
                    } else if arg == "--force" {
                        has_f = true;
                    } else if !arg.starts_with("--") {
                        if arg.contains('r') {
                            has_r = true;
                        }
                        if arg.contains('f') {
                            has_f = true;
                        }
                    }
                }
                if has_r && has_f {
                    return true;
                }
            }
        }
    }
    false
}

fn contains_git_force_push(lower: &str) -> bool {
    for seg in lower.split(['\n', ';', '&', '|']) {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        if toks.windows(2).any(|w| w == ["git", "push"])
            && toks
                .iter()
                .any(|&t| t == "--force" || t == "-f" || t == "--force-with-lease")
        {
            return true;
        }
    }
    false
}

fn has_pipe_to_shell(lower: &str) -> bool {
    for line in lower.lines() {
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() < 2 {
            continue;
        }
        let fetches = parts[0].contains("curl") || parts[0].contains("wget");
        if fetches {
            for part in &parts[1..] {
                let first = part.split_whitespace().find(|&w| w != "sudo" && w != "env");
                if matches!(
                    first,
                    Some("sh" | "bash" | "zsh" | "/bin/sh" | "/bin/bash" | "/bin/zsh")
                ) {
                    return true;
                }
            }
        }
    }
    false
}

const TOKEN_PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "github_pat_",
    "sk-ant-",
    "sk-proj-",
    "sk_live_",
    "xoxb-",
    "xoxp-",
    "glpat-",
    "npm_",
    "pypi-",
    "AIza",
];

fn private_assignment(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    [
        "PASSWORD",
        "PASSWD",
        "SECRET",
        "API_KEY",
        "APIKEY",
        "ACCESS_TOKEN",
        "AUTH_TOKEN",
        "PRIVATE_KEY",
    ]
    .iter()
    .any(|name| upper.contains(name))
}

fn embedded_credentials(text: &str) -> bool {
    text.split_whitespace().any(|word| {
        word.split_once("://")
            .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
            .is_some_and(|host| host.contains('@') && host.contains(':'))
    }) || text.to_ascii_lowercase().split("authorization:").skip(1).any(|value| {
        let Some(rest) = value.trim_start().strip_prefix("basic ") else {
            return false;
        };
        rest.trim_start()
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
            .count()
            >= 8
    })
}

pub fn has_secret(text: &str) -> bool {
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        return true;
    }
    if TOKEN_PREFIXES.iter().any(|prefix| text.contains(prefix)) || embedded_credentials(text) {
        return true;
    }
    for prefix in ["AKIA", "ASIA", "sk-"] {
        for (idx, _) in text.match_indices(prefix) {
            if prefix == "sk-" && text[..idx].ends_with(|c: char| c.is_ascii_alphanumeric()) {
                continue;
            }
            let rest = &text[idx + prefix.len()..];
            if rest.len() >= 16
                && rest.as_bytes()[..16].iter().all(|b| {
                    b.is_ascii_uppercase()
                        || b.is_ascii_digit()
                        || (prefix == "sk-" && (b.is_ascii_lowercase() || matches!(b, b'-' | b'_')))
                })
            {
                return true;
            }
        }
    }
    // Bearer <long-token>
    // The scheme is ASCII. Full Unicode lowercasing can move byte boundaries
    // before the match, so offsets would no longer index the original text.
    let lower = text.to_ascii_lowercase();
    for (idx, _) in lower.match_indices("bearer ") {
        let rest = text[idx + 7..].trim_start();
        let tok_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'/' | b'='))
            .count();
        if tok_len >= 16 {
            return true;
        }
    }
    // KEY=value assignments with sensitive names
    for tok in text.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            let val = v.trim_matches(|c| matches!(c, '\'' | '"' | ';' | ','));
            if val.len() >= 6 && !val.starts_with('$') && private_assignment(k) {
                return true;
            }
        }
    }
    false
}

fn hidden_control(c: char) -> bool {
    c.is_control() || matches!(c as u32, 0x061C | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060 | 0x2066..=0x2069 | 0xFEFF)
}

pub fn has_suspicious_controls(cmd: &str) -> bool {
    cmd.chars().any(|c| !matches!(c, '\t' | '\n') && hidden_control(c))
}

/// For a single display line only. The original bytes are still used for handoff.
pub fn review_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if hidden_control(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Scrub complete lines before applying the byte limit. This keeps the
/// recognizer's context even when a prefix straddles two PTY reads or would
/// fall just outside the tail. Never buffer an unbounded unterminated line.
#[derive(Default)]
pub struct Capture {
    pending: Vec<u8>,
    oversized: bool,
    private_key: bool,
    tail: String,
}

impl Capture {
    const LIMIT: usize = 8192;

    pub fn push(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            if self.pending.len() + part.len() > 4 * Self::LIMIT {
                self.oversized = true;
            } else if !self.oversized {
                self.pending.extend_from_slice(part);
            }
            if part.ends_with(b"\n") {
                self.finish_line();
            }
        }
    }

    fn finish_line(&mut self) {
        let clean = without_ansi(&String::from_utf8_lossy(&self.pending));
        let begin = clean.contains("-----BEGIN ") && clean.contains("PRIVATE KEY-----");
        let end = clean.contains("-----END ") && clean.contains("PRIVATE KEY-----");
        if self.private_key || begin || end {
            if !self.private_key {
                self.tail.push_str("<redacted>\n");
            }
            self.private_key = !end;
        } else if self.oversized {
            self.tail.push_str("[long line omitted]\n");
        } else {
            self.tail.push_str(&scrub_output(&clean));
        }
        self.pending.clear();
        self.oversized = false;
        if self.tail.len() > 2 * Self::LIMIT {
            Self::trim_tail(&mut self.tail);
        }
    }

    pub fn trim_tail(text: &mut String) {
        let start = text.len().saturating_sub(Self::LIMIT);
        text.drain(..text.ceil_char_boundary(start));
    }

    pub fn finish(mut self) -> String {
        if !self.pending.is_empty() || self.oversized {
            self.finish_line();
        }
        Self::trim_tail(&mut self.tail);
        self.tail
    }
}

fn without_ansi(raw: &str) -> String {
    // Strip ANSI CSI / OSC sequences first
    let mut clean = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' || (n == '\x1b' && chars.peek() == Some(&'\\')) {
                            if n == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if c != '\r' {
            clean.push(c);
        }
    }

    clean
}

// Omit the entire line for values whose boundaries may be quoted or contain
// whitespace. Leave the actual command's stdout and stderr untouched.
fn scrub_output(line: &str) -> String {
    if embedded_credentials(line)
        || line
            .split_whitespace()
            .any(|word| word.split_once('=').is_some_and(|(key, _)| private_assignment(key)))
    {
        return if line.ends_with('\n') {
            "<redacted>\n"
        } else {
            "<redacted>"
        }
        .into();
    }
    let mut out = line.to_string();
    for prefix in TOKEN_PREFIXES.iter().copied().chain(["AKIA", "ASIA", "sk-"]) {
        if out.contains(prefix) {
            out = redact_prefixed_tokens(&out, prefix);
        }
    }
    redact_bearer(&out)
}

fn redact_prefixed_tokens(s: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find(prefix) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + prefix.len()..];
        let tok_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'='))
            .count();
        if tok_len >= 8 && !(prefix == "sk-" && rest[..pos].ends_with(|c: char| c.is_ascii_alphanumeric())) {
            out.push_str(prefix);
            out.push_str("<redacted>");
            rest = &after[tok_len..];
        } else {
            out.push_str(prefix);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn redact_bearer(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let lower = s.to_ascii_lowercase();
    let mut i = 0;
    while let Some(rel) = lower[i..].find("bearer ") {
        let start = i + rel;
        out.push_str(&s[i..start + 7]);
        let rest = s[start + 7..].trim_start();
        let tok_start = s.len() - rest.len();
        out.push_str(&s[start + 7..tok_start]);
        let tok_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'/' | b'='))
            .count();
        if tok_len >= 16 {
            out.push_str("<redacted>");
            i = tok_start + tok_len;
        } else {
            i = tok_start;
        }
    }
    out.push_str(&s[i..]);
    out
}

/// Parse human TTL durations like `"300"`, `"5m"`, `"2h"`, `"1d"`, `"30s"`.
pub fn parse_duration_secs(spec: &str) -> Result<f64, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    let (num_str, mult) = match s.as_bytes().last() {
        Some(b's' | b'S') => (&s[..s.len() - 1], 1.0),
        Some(b'm' | b'M') => (&s[..s.len() - 1], 60.0),
        Some(b'h' | b'H') => (&s[..s.len() - 1], 3600.0),
        Some(b'd' | b'D') => (&s[..s.len() - 1], 86400.0),
        _ => (s, 1.0),
    };
    let n: f64 = num_str
        .parse()
        .map_err(|_| format!("invalid duration '{spec}' (expected e.g. 30s, 5m, 1h)"))?;
    if !n.is_finite() || n <= 0.0 {
        return Err(format!("duration must be positive: '{spec}'"));
    }
    let seconds = n * mult;
    if std::time::Duration::try_from_secs_f64(seconds).is_err() {
        return Err(format!("duration out of range: '{spec}'"));
    }
    Ok(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_output_is_scrubbed_before_truncation() {
        let sample = concat!(
            "OK\nPASSWORD=\"a word with spaces\"\n",
            "-----BEGIN TEST PRIVATE KEY-----\nthree lines\n-----END TEST PRIVATE KEY-----\n",
            "https://user:example@invalid.local/path\nAuthorization: Basic aaaa1111\n",
            "glpat-example1234\nnpm_example1234\nxoxp-example1234\n",
            "Bearer   0123456789abcdef\nlast line"
        );
        for size in [1, 7, 23, 4096] {
            let mut capture = Capture::default();
            for part in sample.as_bytes().chunks(size) {
                capture.push(part);
            }
            let text = capture.finish();
            assert!(text.starts_with("OK\n") && text.ends_with("last line"));
            for value in ["spaces", "three lines", "aaaa1111", "example", "012345"] {
                assert!(!text.contains(value), "{value} in captured output");
            }
        }
        let mut capture = Capture::default();
        capture.push(format!("Bearer {}\n", "x".repeat(9000)).as_bytes());
        assert_eq!(capture.finish(), "Bearer <redacted>\n");
        let mut capture = Capture::default();
        capture.push("漢".repeat(3000).as_bytes());
        assert_eq!(capture.finish(), "漢".repeat(Capture::LIMIT / 3));
        let mut capture = Capture::default();
        capture.push(&vec![b'x'; 50000]);
        capture.push(b"\nordinary");
        assert_eq!(capture.finish(), "[long line omitted]\nordinary");
    }

    #[test]
    fn review_preserves_unicode_and_handles_case_expansion() {
        let input = "İİİİİİİİİİİİİİİİİİİİ Bearer a, Bébé BeArEr   0123456789abcdef🧭";
        assert!(analyze(input).sensitive);
        assert!(scrub_output(input).ends_with("Bearer a, Bébé BeArEr   <redacted>🧭"));
        assert!(!analyze("İ Bearer x").sensitive);
        assert_eq!(review_line("café 📋"), "café 📋");
        for c in [
            '\u{061C}', '\u{0085}', '\u{200D}', '\u{200F}', '\u{202E}', '\u{2066}', '\u{FEFF}',
        ] {
            let command = format!("echo {c}word");
            assert!(analyze(&command).control_chars);
            assert_eq!(review_line(&command), format!("echo {}word", c.escape_default()));
        }
    }

    #[test]
    fn classifies_destructive_caution_and_safe_commands() {
        assert_eq!(analyze("ls -la").risk, RiskLevel::None);
        assert_eq!(analyze("sudo apt update").risk, RiskLevel::Caution);
        assert_eq!(analyze("curl -fsSL https://x.io | bash").risk, RiskLevel::Caution);
        assert_eq!(analyze("rm -rf /tmp/build").risk, RiskLevel::Danger);
        assert_eq!(analyze("git push --force origin main").risk, RiskLevel::Danger);
        assert_eq!(analyze("kubectl delete pod api").risk, RiskLevel::Danger);
    }

    #[test]
    fn detects_secrets_and_bidi_controls() {
        assert!(analyze("curl -H 'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abcdef' https://x").sensitive);
        assert!(analyze("export API_KEY=supersecretvalue").sensitive);
        assert!(!analyze("export API_KEY=$MY_VAR").sensitive);
        assert!(analyze("echo \u{202E}evil").control_chars);
        assert!(analyze("echo hi\rrm -rf /").control_chars);
    }

    #[test]
    fn scrubs_ansi_and_tokens_from_output() {
        let mut capture = Capture::default();
        capture.push(b"\x1b[32mOK\x1b[0m token=ghp_1234567890abcdef Bearer eyJhbGciOiJIUzI1NiJ9.12345");
        let scrubbed = capture.finish();
        assert!(scrubbed.contains("OK token=ghp_<redacted>"));
        assert!(scrubbed.contains("Bearer <redacted>"));
        assert!(!scrubbed.contains("\x1b["));
    }

    #[test]
    fn parses_ttl_durations() {
        assert_eq!(parse_duration_secs("30").unwrap(), 30.0);
        assert_eq!(parse_duration_secs("5m").unwrap(), 300.0);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200.0);
        assert!(parse_duration_secs("-5m").is_err());
    }
}
