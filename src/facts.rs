//! What a pane is doing, read from records instead of asked of a model.
//!
//! A coding agent keeps a transcript and a status file; a shell reports each command and how it
//! ended. Between them they already hold everything a row needs, for free and always current. The
//! screen is the last resort, used only for the last line on it.

use crate::briefing::Verdict;
use crate::redact::redact;
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Working,
    /// A question is open and only the person can close it.
    Waiting,
    Finished,
    Failed(Option<i32>),
    Idle,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Working => "working",
            State::Waiting => "waiting",
            State::Finished => "finished",
            State::Failed(_) => "failed",
            State::Idle => "idle",
        }
    }
    pub fn verdict(self) -> Verdict {
        match self {
            State::Working => Verdict::Running,
            State::Waiting => Verdict::Blocked,
            State::Finished => Verdict::Done,
            State::Failed(_) => Verdict::Failed,
            State::Idle => Verdict::Context,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    /// The conversation's own title, or the command.
    pub title: String,
    /// `None` when the source cannot say: a row then keeps the verdict it had.
    pub state: Option<State>,
    /// The person's last request, for an agent.
    pub ask: String,
    /// The latest action, reply, question, or line of output.
    pub now: String,
    /// When that happened, unix seconds. 0 = unknown.
    pub ts: u64,
    /// Which record this came from: `conversation`, `shell` or `screen`.
    pub from: &'static str,
}

impl Facts {
    pub fn exit(&self) -> Option<i32> {
        match self.state {
            Some(State::Failed(code)) => code,
            _ => None,
        }
    }
    /// The verdict string a watch files in the journal: `blocked:` / `failed:` / `done:`.
    pub fn verdict_line(&self) -> Option<String> {
        let said = if self.now.is_empty() { &self.title } else { &self.now };
        match self.state? {
            State::Waiting => Some(format!("blocked: {said}")),
            State::Failed(_) => Some(format!("failed: {said}")),
            State::Finished => Some(format!("done: {said}")),
            State::Working | State::Idle => None,
        }
    }
    pub fn json(&self) -> Value {
        serde_json::json!({
            "title": self.title, "state": self.state.map(State::label), "ask": self.ask,
            "now": self.now, "ts": self.ts, "from": self.from, "exit": self.exit(),
        })
    }
}

/// One line, no markdown, no control characters, no secrets, cut at a word.
fn tidy(s: &str, max: usize) -> String {
    let plain: String = redact(s)
        .chars()
        .filter(|c| !matches!(c, '`' | '*' | '#' | '|'))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let one = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        return one;
    }
    let cut: String = one.chars().take(max - 1).collect();
    let end = cut.rfind(' ').filter(|i| *i > cut.len() / 2).unwrap_or(cut.len());
    format!("{}…", &cut[..end])
}

/// Where each sentence ends: after `.`, `!`, `?` or `:` followed by a space, so `refund.ts` and
/// `0.7.11` are not sentence breaks.
fn sentences(p: &str) -> Vec<&str> {
    let (mut out, mut from) = (Vec::new(), 0);
    for (i, c) in p.char_indices() {
        let next = i + c.len_utf8();
        if matches!(c, '.' | '!' | '?' | ':') && p[next..].starts_with(char::is_whitespace) {
            out.push(p[from..next].trim());
            from = next;
        }
    }
    out.push(p[from..].trim());
    out.retain(|s| !s.is_empty());
    out
}

fn first_sentence(text: &str) -> String {
    text.lines()
        .map(|l| l.trim().trim_matches(|c| matches!(c, '*' | '#' | '-' | '=' | '`' | '|' | ' ')))
        .find(|l| l.chars().any(char::is_alphanumeric))
        .and_then(|l| sentences(l).into_iter().next().map(|s| tidy(s, 140)))
        .unwrap_or_default()
}

/// The question a reply ends on, if it ends on one. Pleasantries are not questions.
fn closing_question(text: &str) -> Option<String> {
    let last = text.split("\n\n").map(str::trim).filter(|p| !p.is_empty()).last()?;
    let last = last.trim_end_matches(|c| matches!(c, '*' | '_' | '`' | ')' | '"' | ' '));
    if !last.ends_with('?') {
        return None;
    }
    let line = last.lines().next_back()?;
    let q = sentences(line).pop()?;
    let low = q.to_lowercase();
    if low.contains("anything else") || low.contains("let me know if") {
        return None;
    }
    Some(tidy(q, 160))
}

/// A tool call in words. Bash and helper agents carry their own description.
fn doing(name: &str, input: &Value) -> String {
    let get = |k: &str| input[k].as_str().unwrap_or("");
    let file = || get("file_path").rsplit(['/', '\\']).next().unwrap_or("").to_string();
    match name {
        "Bash" if !get("description").is_empty() => tidy(get("description"), 120),
        "Bash" => tidy(get("command"), 120),
        "Edit" | "MultiEdit" | "NotebookEdit" => format!("Editing {}", file()),
        "Write" => format!("Writing {}", file()),
        "Read" => format!("Reading {}", file()),
        "Grep" | "Glob" => format!("Searching for {}", tidy(get("pattern"), 60)),
        "Agent" | "Task" => format!("Helper agent: {}", tidy(get("description"), 80)),
        "WebFetch" | "WebSearch" => "Looking on the web".into(),
        "TodoWrite" | "TaskCreate" | "TaskUpdate" => "Updating its task list".into(),
        other => format!("Using {}", other.rsplit("__").next().unwrap_or(other).replace('_', " ")),
    }
}

enum Last {
    Nothing,
    Asked,
    Did(String),
    Said(String),
    Question(String),
    Error(String),
    Stopped,
}

/// A Claude Code transcript, read forward and kept: each look reads only what was added.
pub struct Conversation {
    pub chat: String,
    path: std::path::PathBuf,
    at: u64,
    title: String,
    titled_by_hand: bool,
    ask: String,
    last: Last,
    mid_turn: bool,
    ts: u64,
}

/// How far back the first look reaches. `timeline.rs` measured 4 MB at about 18 ms.
const FIRST_LOOK: u64 = 4 * 1024 * 1024;

impl Conversation {
    pub fn open(chat: &str) -> Option<Self> {
        let path = crate::conv::transcript_for(chat)?;
        Some(Self::at(chat, path))
    }
    pub fn at(chat: &str, path: std::path::PathBuf) -> Self {
        Conversation {
            chat: chat.into(), path, at: 0, title: String::new(), titled_by_hand: false,
            ask: String::new(), last: Last::Nothing, mid_turn: false, ts: 0,
        }
    }

    /// Read what was added since the last look. An error means the file could not be read, which
    /// the row says instead of repeating what it knew.
    pub fn refresh(&mut self) -> std::io::Result<()> {
        // Read from the file it moved from, until it has its own.
        if self.path.file_stem().is_some_and(|s| s != self.chat.as_str()) {
            if let Some(path) = crate::conv::transcript_for(&self.chat).filter(|p| *p != self.path) {
                *self = Self::at(&self.chat, path);
            }
        }
        let mut f = std::fs::File::open(&self.path)?;
        let len = f.metadata()?.len();
        if len < self.at {
            *self = Self::at(&self.chat, self.path.clone()); // rewritten underneath us
        }
        if len == self.at {
            return Ok(());
        }
        let from = if self.at == 0 { len.saturating_sub(FIRST_LOOK) } else { self.at };
        f.seek(SeekFrom::Start(from))?;
        let mut buf = Vec::new();
        f.take(len - from).read_to_end(&mut buf)?;
        // Only whole lines: the last one may still be being written.
        let Some(end) = buf.iter().rposition(|b| *b == b'\n') else { return Ok(()) };
        for line in buf[..end].split(|b| *b == b'\n') {
            if let Ok(v) = serde_json::from_slice::<Value>(line) {
                self.feed(&v);
            }
        }
        self.at = from + end as u64 + 1;
        Ok(())
    }

    pub fn feed(&mut self, v: &Value) {
        for (key, by_hand) in [("customTitle", true), ("agentName", true), ("aiTitle", false)] {
            if let Some(t) = v[key].as_str().filter(|t| !t.is_empty()) {
                if by_hand || !self.titled_by_hand {
                    self.title = tidy(t, 80);
                    self.titled_by_hand |= by_hand;
                }
            }
        }
        // A helper agent's own turns are not this conversation's.
        if v["isSidechain"].as_bool() == Some(true) {
            return;
        }
        let content = &v["message"]["content"];
        let blocks = content.as_array().map(Vec::as_slice).unwrap_or(&[]);
        match v["type"].as_str() {
            Some("user") => {
                let text = content.as_str().map(str::to_string).unwrap_or_else(|| {
                    blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
                });
                let text = crate::timeline::without_reminders(&text);
                self.stamp(v);
                if text.starts_with("[Request interrupted") {
                    self.last = Last::Stopped;
                    self.mid_turn = false;
                    return;
                }
                // Tool results, and notes the harness files as user messages, continue a turn.
                let person = match v["origin"]["kind"].as_str() {
                    Some(kind) => kind == "human",
                    None => !crate::timeline::is_machinery(&text),
                };
                if text.is_empty() || crate::timeline::is_machinery(&text) {
                    return;
                }
                self.mid_turn = true;
                // Claude Code's own summary of a shortened conversation carries no sender, and does not
                // always open with the same words. The flag is what says so.
                let recap = v["isCompactSummary"].as_bool() == Some(true);
                if person && !recap && v["isMeta"].as_bool() != Some(true) {
                    self.ask = tidy(&text, 140);
                    self.last = Last::Asked;
                }
            }
            Some("assistant") => {
                self.stamp(v);
                let text = blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n\n");
                if v["isApiErrorMessage"].as_bool() == Some(true) {
                    self.last = Last::Error(first_sentence(&text));
                    self.mid_turn = false;
                    return;
                }
                if !text.trim().is_empty() {
                    self.last = match closing_question(&text) {
                        Some(q) => Last::Question(q),
                        None => Last::Said(first_sentence(&text)),
                    };
                }
                for b in blocks.iter().filter(|b| b["type"] == "tool_use") {
                    let name = b["name"].as_str().unwrap_or("a tool");
                    self.last = match b["input"]["questions"][0]["question"].as_str() {
                        Some(q) if name == "AskUserQuestion" => Last::Question(tidy(q, 160)),
                        _ => Last::Did(doing(name, &b["input"])),
                    };
                }
                self.mid_turn = !matches!(
                    v["message"]["stop_reason"].as_str(),
                    Some("end_turn" | "stop_sequence" | "refusal" | "max_tokens")
                );
            }
            _ => {}
        }
    }

    fn stamp(&mut self, v: &Value) {
        if let Some(ts) = v["timestamp"].as_str().and_then(crate::timeline::epoch_secs) {
            self.ts = ts;
        }
    }

    /// `status` is Claude Code's own word for what the process is doing; `menu` is a question open
    /// on the screen, which it draws before it files anything.
    pub fn facts(&self, status: Option<&str>, menu: Option<&str>) -> Facts {
        let working = match status {
            Some("busy") => true,
            Some("idle") => false,
            _ => self.mid_turn,
        };
        let (state, now) = match (&self.last, menu) {
            (_, Some(q)) => (State::Waiting, tidy(q, 160)),
            // Asked through a tool, so the turn is still open while it waits.
            (Last::Question(q), _) if !working || self.mid_turn => (State::Waiting, q.clone()),
            (Last::Error(e), _) if !working => (State::Failed(None), e.clone()),
            (Last::Stopped, _) if !working => (State::Idle, "You stopped it".into()),
            (Last::Nothing, _) => (if working { State::Working } else { State::Idle }, String::new()),
            (Last::Asked | Last::Stopped, _) if working => (State::Working, "Thinking".into()),
            (Last::Asked, _) => (State::Idle, String::new()),
            (Last::Did(s) | Last::Said(s) | Last::Question(s) | Last::Error(s), _) if working => {
                (State::Working, s.clone())
            }
            (Last::Said(s), _) => (State::Finished, s.clone()),
            (Last::Did(s), _) => (State::Idle, format!("Stopped at: {s}")),
            (_, _) => (State::Idle, String::new()),
        };
        Facts {
            title: self.title.clone(), state: Some(state), ask: self.ask.clone(), now,
            ts: self.ts, from: "conversation",
        }
    }
}

/// Did a command end the way its owner meant? Ctrl-C and Ctrl-Z are their own doing.
pub fn fine(code: i32) -> bool {
    matches!(code, 0 | 130 | 146 | 148)
}

/// The last command a shell reported, and how it ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ran {
    pub command: String,
    /// 0 where the shell only reports endings (bash before 4.4).
    pub started: u64,
    /// `None` while it runs.
    pub ended: Option<(u64, Option<i32>)>,
    /// The last line it printed.
    pub line: String,
}

impl Ran {
    /// Ran long enough that its ending is news. `false` where the shell could not say when it began.
    pub fn long(&self) -> bool {
        self.started > 0 && self.ended.is_some_and(|(at, _)| at.saturating_sub(self.started) >= crate::briefing::GOODNEWS_SECS)
    }

    pub fn facts(&self, screen_line: &str) -> Facts {
        let (state, ts, now) = match self.ended {
            None => (State::Working, self.started, screen_line),
            Some((at, Some(code))) if !fine(code) => {
                (State::Failed(Some(code)), at, self.line.as_str())
            }
            Some((at, _)) => (State::Finished, at, self.line.as_str()),
        };
        Facts {
            title: tidy(&self.command, 100), state: Some(state), ask: String::new(),
            now: tidy(now, 160), ts, from: "shell",
        }
    }
}

/// For a program with no record of its own: its name, and the last line on its screen.
pub fn from_screen(program: &str, line: &str, why: &str) -> Facts {
    let now = match (why, line) {
        ("", l) => tidy(l, 160),
        (w, "") => w.into(),
        (w, l) => format!("{w} · {}", tidy(l, 120)),
    };
    Facts { title: program.into(), state: None, ask: String::new(), now, ts: 0, from: "screen" }
}

/// The last line with words on it, skipping a box's border and an empty prompt.
pub fn last_line(screen: &str) -> &str {
    screen.lines().rev().map(str::trim).find(|l| l.chars().filter(|c| c.is_alphanumeric()).count() > 2).unwrap_or("")
}

/// The briefing: counts, then what needs the person first. Built from the rows, so it cannot
/// disagree with them.
pub fn brief<'a>(rows: impl Iterator<Item = (Verdict, &'a str, &'a str)>) -> String {
    let rows: Vec<_> = rows.collect();
    let count = |v: Verdict, word: &str| {
        let n = rows.iter().filter(|r| r.0 == v).count();
        (n > 0).then(|| format!("{n} {word}"))
    };
    let line = |parts: [Option<String>; 2]| {
        let l = parts.into_iter().flatten().collect::<Vec<_>>().join(", ");
        (!l.is_empty()).then(|| format!("{l}."))
    };
    let counts: Vec<String> = [
        line([count(Verdict::Blocked, "waiting on you"), count(Verdict::Failed, "failed")]),
        line([count(Verdict::Running, "working"), count(Verdict::Done, "finished")]),
        count(Verdict::Stalled, "gone quiet.").map(|s| s.to_string()),
    ]
    .into_iter()
    .flatten()
    .collect();
    if counts.is_empty() {
        return "Nothing is running and nothing is waiting on you.".into();
    }
    let first = [Verdict::Blocked, Verdict::Failed, Verdict::Stalled]
        .iter()
        .find_map(|v| rows.iter().find(|r| r.0 == *v && !r.2.is_empty()));
    match first {
        Some((_, name, now)) => format!("{}\n\n{name}: {now}", counts.join(" ")),
        None => counts.join(" "),
    }
}
