//! Nothing secret-shaped leaves this machine.
//!
//! `agent::chat_inner` passes every message through [`redact`] on its way out, so no caller has to
//! remember to. The stores stay intact on disk: they are the user's own local files.

use std::path::PathBuf;

const REDACTED: &str = "[REDACTED]";

/// `~/.mars/denylist` — literal strings that must never enter a prompt, one per
/// line (`#` comments). `MARS_DENYLIST` overrides the path (tests/eval).
pub fn denylist_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MARS_DENYLIST") {
        return Some(PathBuf::from(p));
    }
    crate::sys::paths::home_dir().map(|h| h.join(".mars").join("denylist"))
}

fn denylist() -> Vec<String> {
    let Some(path) = denylist_path() else { return Vec::new() };
    let Ok(s) = std::fs::read_to_string(path) else { return Vec::new() };
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Machine-generated credential prefixes (provider keys, PATs, Slack tokens,
/// AWS key ids, JWTs). A hit redacts the whole token run when it is long
/// enough to be a credential rather than a word.
const TOKEN_PREFIXES: [&str; 12] =
    ["sk-", "gsk_", "ghp_", "gho_", "github_pat_", "xoxb-", "xoxp-", "xoxs-", "AKIA", "AIza", "eyJ",
     "ABSKQmVk"]; // AWS Bedrock API keys base64-encode to an "ABSKQmVk…" prefix

/// Names whose `=`/`:` values are secrets by construction. Matched as a
/// suffix-insensitive scan (so `GITHUB_TOKEN=` and `--token=` both hit);
/// over-redacting a value is harmless, leaking one is not.
const SECRET_NAMES: [&str; 11] =
    ["password", "passwd", "pwd", "token", "secret", "api_key", "apikey", "access_key", "authorization",
     "api-key", "aws_bearer_token_bedrock"];

fn token_char(c: char, jwt: bool) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-' || (jwt && c == '.')
}

fn redact_token_prefixes(mut s: String) -> String {
    for pre in TOKEN_PREFIXES {
        let mut from = 0;
        while let Some(pos) = s[from..].find(pre).map(|p| p + from) {
            let boundary_ok = s[..pos]
                .chars()
                .next_back()
                .map(|c| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(true);
            let jwt = pre == "eyJ";
            let end = s[pos..]
                .char_indices()
                .find(|(_, c)| !token_char(*c, jwt))
                .map(|(o, _)| pos + o)
                .unwrap_or(s.len());
            if boundary_ok && end - pos >= 20 {
                s.replace_range(pos..end, REDACTED);
                from = pos + REDACTED.len();
            } else {
                from = pos + pre.len();
            }
        }
    }
    s
}

fn redact_assignments(mut s: String) -> String {
    for name in SECRET_NAMES {
        let mut from = 0;
        loop {
            let lower = s.to_ascii_lowercase();
            let Some(pos) = lower[from..].find(name).map(|p| p + from) else { break };
            let after = pos + name.len();
            let Some(sep) = s[after..].chars().next() else { break };
            if sep != '=' && sep != ':' {
                from = after;
                continue;
            }
            let mut val_start = after + 1;
            while s[val_start..].starts_with(' ') {
                val_start += 1;
            }
            // `Authorization: Bearer <tok>` — keep the scheme, redact the token.
            if s[val_start..].to_ascii_lowercase().starts_with("bearer ") {
                val_start += "bearer ".len();
            }
            let val_end = s[val_start..]
                .char_indices()
                .find(|(_, c)| c.is_whitespace())
                .map(|(o, _)| val_start + o)
                .unwrap_or(s.len());
            if val_end > val_start && &s[val_start..val_end] != REDACTED {
                s.replace_range(val_start..val_end, REDACTED);
                from = val_start + REDACTED.len();
            } else {
                from = val_end.max(after);
            }
        }
    }
    s
}

fn redact_url_credentials(mut s: String) -> String {
    let mut from = 0;
    while let Some(pos) = s[from..].find("://").map(|p| p + from) {
        let auth_start = pos + 3;
        let end = s[auth_start..]
            .char_indices()
            .find(|(_, c)| c.is_whitespace() || *c == '/')
            .map(|(o, _)| auth_start + o)
            .unwrap_or(s.len());
        let authority = &s[auth_start..end];
        if let Some(at) = authority.rfind('@') {
            if let Some(colon) = authority[..at].find(':') {
                let pw_start = auth_start + colon + 1;
                let pw_end = auth_start + at;
                if &s[pw_start..pw_end] != REDACTED {
                    s.replace_range(pw_start..pw_end, REDACTED);
                    from = pw_start + REDACTED.len();
                    continue;
                }
            }
        }
        from = auth_start;
    }
    s
}

/// Scrub one memory/history line before prompt injection: denylist literals,
/// known credential prefixes, `password=`/`token:`-style values, and
/// `user:pass@host` URL credentials. Always on — there is deliberately no
/// knob to disable it.
pub fn redact(line: &str) -> String {
    let mut s = line.to_string();
    for entry in denylist() {
        s = s.replace(&entry, REDACTED);
    }
    redact_url_credentials(redact_assignments(redact_token_prefixes(s)))
}
