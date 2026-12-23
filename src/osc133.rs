//! OSC-133 shell-integration scanner — exact command boundaries for the ledger.
//!
//! A terminal is an opaque byte grid; the verdict ladder can only *guess* a
//! command's outcome from the tail. Shell integration (the FinalTerm/iTerm2/VS
//! Code "semantic prompt" markers) annotates the byte stream with ground truth:
//! where each command starts and ends, its exit code, its cwd, and — with the VS
//! Code `633;E` extension — the command text. This scanner reads those markers
//! out of the raw PTY stream (alongside vt100 rendering) and turns them into
//! exact ledger records. See design_ideas/movement-1-ledger-spec.md §Phase B.
//!
//! It is purely additive: a shell that emits no markers produces no events, so
//! existing panes are unaffected. [`integrate`] makes the zsh and bash panes Mars
//! opens emit them; any other source (fish 4, iTerm2, VS Code) is read the same way.
//!
//! Markers handled (each `ESC ] … ST`, ST = BEL or `ESC \`):
//!   - `133 ; C`            command pre-execution (start)
//!   - `133 ; D [; <exit>]` command finished, with exit code
//!   - `633 ; E ; <cmd>`    the command line (VS Code extension)
//!   - `7 ; file://host/path`  the cwd

const MAX_OSC: usize = 8192;

#[derive(PartialEq, Eq, Clone, Copy)]
enum State {
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

/// A command boundary event surfaced from the stream.
#[derive(Debug, PartialEq, Eq)]
pub enum CmdEvent {
    /// A command began executing (`133;C`) — the caller stamps the start time.
    Start { command: Option<String> },
    /// A command finished (`133;D`) with its exact facts.
    End {
        command: Option<String>,
        cwd: Option<String>,
        exit: Option<i32>,
        /// The last line of words it printed.
        line: String,
    },
}

/// Incremental OSC scanner. One per terminal, fed the raw PTY bytes; state (a
/// partial OSC split across reads, the latest cwd, the pending command text)
/// persists across `feed` calls.
pub struct Scanner {
    state: State,
    buf: Vec<u8>,
    cwd: Option<String>,
    command: Option<String>,
    /// The line being printed, and the last finished one with words on it.
    line: Vec<u8>,
    said: String,
    returned: bool,
}

impl Default for Scanner {
    fn default() -> Self {
        Scanner { state: State::Ground, buf: Vec::new(), cwd: None, command: None, line: Vec::new(), said: String::new(), returned: false }
    }
}

impl Scanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of PTY bytes; returns any command-boundary events completed
    /// within it. Non-OSC bytes are ignored (vt100 renders them).
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<CmdEvent> {
        let mut out = Vec::new();
        for &b in bytes {
            match self.state {
                State::Ground => {
                    if b == 0x1b {
                        self.state = State::Esc;
                    } else {
                        self.print(b);
                    }
                }
                State::Esc => {
                    self.buf.clear();
                    self.state = match b {
                        b']' => State::Osc,
                        b'[' => State::Csi,
                        _ => State::Ground, // some other escape; vt100 handles it
                    };
                }
                State::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        // A full-screen program came or went: what it drew is not a line of output.
                        if self.buf == b"?1049" {
                            self.line.clear();
                            self.said.clear();
                        }
                        self.state = State::Ground;
                    } else if self.buf.len() < 64 {
                        self.buf.push(b);
                    }
                }
                State::Osc => {
                    if b == 0x07 {
                        self.finish(&mut out);
                        self.state = State::Ground;
                    } else if b == 0x1b {
                        self.state = State::OscEsc;
                    } else if self.buf.len() < MAX_OSC {
                        self.buf.push(b);
                    } else {
                        self.buf.clear();
                        self.state = State::Ground; // runaway OSC; drop
                    }
                }
                State::OscEsc => {
                    if b == b'\\' {
                        self.finish(&mut out);
                    }
                    // A non-`\` after ESC is malformed; drop the OSC either way.
                    self.state = State::Ground;
                }
            }
        }
        out
    }

    fn last_line(&mut self) -> String {
        self.end_line();
        std::mem::take(&mut self.said)
    }

    fn print(&mut self, b: u8) {
        match b {
            b'\n' => self.end_line(),
            // A progress bar redraws its line: keep only the latest drawing.
            b'\r' => self.returned = true,
            _ => {
                if std::mem::take(&mut self.returned) {
                    self.line.clear();
                }
                if self.line.len() < 512 {
                    self.line.push(b);
                }
            }
        }
    }

    fn end_line(&mut self) {
        self.returned = false;
        let line = String::from_utf8_lossy(&std::mem::take(&mut self.line)).trim().to_string();
        if line.chars().filter(|c| c.is_alphanumeric()).count() > 2 {
            self.said = line;
        }
    }

    fn finish(&mut self, out: &mut Vec<CmdEvent>) {
        let s = String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned();
        let (num, rest) = match s.split_once(';') {
            Some((n, r)) => (n, r),
            None => (s.as_str(), ""),
        };
        match num {
            "133" => {
                let code = rest.split(';').next().unwrap_or("");
                match code {
                    "C" => {
                        self.line.clear();
                        self.said.clear();
                        out.push(CmdEvent::Start { command: self.command.clone() });
                    }
                    "D" => {
                        let exit = rest
                            .split(';')
                            .nth(1)
                            .and_then(|x| x.trim().parse::<i32>().ok());
                        out.push(CmdEvent::End {
                            command: self.command.take(),
                            cwd: self.cwd.clone(),
                            exit,
                            line: self.last_line(),
                        });
                    }
                    _ => {} // A / B: prompt boundaries, not needed for the ledger
                }
            }
            // `633;E;<cmd>` carries the command line (VS Code). A trailing `;nonce`
            // is rare and kept verbatim in v1 (commands can contain `;` anyway).
            "633" => {
                if let Some(cmd) = rest.strip_prefix("E;") {
                    self.command = Some(cmd.to_string());
                }
            }
            // `7 ; file://host/path` — the live cwd.
            "7" => {
                if let Some(after) = rest.strip_prefix("file://") {
                    if let Some(i) = after.find('/') {
                        self.cwd = Some(after[i..].to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Map a completed command event to a ledger entry — but only when it is
/// *noteworthy*: an exact failure (nonzero exit), or a long-running command's
/// conclusion. Trivial quick successes stay unlogged (as today), keeping the
/// shared journal — and its summary/mission consumers — lean. Full per-command
/// trace capture (every `ls`) is a Ground-Control-scale separate store, deferred.
/// The command text is redacted before it is stored.
pub fn to_ledger_entry(
    session: &str,
    surface: &str,
    command: Option<String>,
    cwd: Option<String>,
    exit: Option<i32>,
    dur_secs: Option<u64>,
) -> Option<crate::worklog::WorkEntry> {
    let failed = exit.is_some_and(|c| !crate::facts::fine(c));
    let long = dur_secs.map(|d| d >= crate::briefing::GOODNEWS_SECS).unwrap_or(false);
    if !failed && !long {
        return None;
    }
    let command = command.map(|c| crate::redact::redact(&c));
    let what = command.as_deref().unwrap_or("a command");
    let verdict = match exit.filter(|_| failed) {
        Some(code) => format!("failed: {what} (exit {code})"),
        None => format!("done: {what}"),
    };
    Some(crate::worklog::WorkEntry {
        ts: crate::worklog::now_secs(),
        session: session.to_string(),
        tab: surface.to_string(),
        verdict,
        failed,
        dur_secs,
        cwd: cwd.unwrap_or_default(),
        command,
        exit,
        error_excerpt: None,
    })
}

/// Make the shell Mars is about to open report its commands. zsh is pointed at a folder whose one
/// file hands straight back to the person's own; bash gets a startup file that reads theirs first.
/// Any other shell, or a folder that cannot be written, opens exactly as before.
pub fn integrate(cmd: &mut portable_pty::CommandBuilder, shell: &str) {
    let Some(dir) = crate::sys::paths::home_dir().map(|h| h.join(".mars").join("shell")) else { return };
    let put = |name: &str, body: &str| {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).is_ok_and(|had| had == body) {
            return Some(path);
        }
        std::fs::create_dir_all(&dir).ok()?;
        // Whole or not at all: another shell may be reading it.
        let part = dir.join(format!("{name}.{}", std::process::id()));
        std::fs::write(&part, body).ok()?;
        std::fs::rename(&part, &path).ok()?;
        Some(path)
    };
    match std::path::Path::new(shell).file_name().and_then(|n| n.to_str()) {
        Some("zsh") if put(".zshenv", include_str!("shell/zshenv")).is_some() => {
            if let Some(theirs) = std::env::var_os("ZDOTDIR") {
                cmd.env("MARS_ZDOTDIR", theirs);
            }
            cmd.env("ZDOTDIR", &dir);
        }
        Some("bash") => {
            if let Some(rc) = put("bashrc", include_str!("shell/bashrc")) {
                cmd.arg("--rcfile");
                cmd.arg(rc);
            }
        }
        _ => {}
    }
}
