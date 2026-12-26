//! The agent conversation as ROWS — what happened, in order, with structure.
//!
//! [`crate::conv`] reads the same transcript for a different reader: it produces prose for a model
//! to fold into a gist. This produces typed rows for a person to skim on a phone, where a wall of
//! terminal output is the wrong shape and scrolling it with a thumb is worse.
//!
//! The two share a source and nothing else, which is why this is a sibling module rather than a
//! mode of that one: the gist wants meaning and drops detail, a timeline wants the sequence and
//! keeps it.
//!
//! **Nothing here fails on unfamiliar input.** A record shape we do not know becomes
//! [`Row::Unknown`] carrying its own type name, never a parse error and never a dropped line. The
//! transcript belongs to another program that changes on its own schedule; a reader that breaks
//! when Claude Code adds a block type is a reader that breaks on somebody else's release day. The
//! phone can always fall through to the terminal, which is the honest view of anything we cannot
//! name.

use serde_json::Value;

/// How far a tool call got. `Running` is not a guess — it means no result has appeared yet, which
/// on a live transcript is the common and interesting case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Ok,
    Failed,
}

impl ToolStatus {
    fn as_str(self) -> &'static str {
        match self {
            ToolStatus::Running => "running",
            ToolStatus::Ok => "ok",
            ToolStatus::Failed => "failed",
        }
    }
}

/// A repository change, as small as it can be while still being checkable.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub before: Option<String>,
    pub after: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    User { text: String },
    Assistant { text: String },
    Tool {
        id: String,
        name: String,
        summary: String,
        status: ToolStatus,
        detail: Option<String>,
        /// What an edit replaced, and with what. Carried only for the tools that CHANGE the repo,
        /// because those are the rows a supervisor actually audits — "it edited three files" is
        /// worth nothing without "and here is what it put there". Everything else keeps `detail`,
        /// which is the tool's own output.
        change: Option<Change>,
        /// Seconds between the call and its result. A supervisor's second question about any
        /// command is how long it took, and the transcript timestamps both ends, so answering it
        /// costs a subtraction.
        secs: Option<u64>,
        /// The reply that issued this call. Calls issued together share it.
        msg: String,
    },
    /// Something Claude Code filed as a `user` record that no person typed: a background task
    /// finishing, another agent's message, a compaction summary, an interrupt notice.
    Event { from: &'static str, title: String, text: String, call: String },
    /// The model thinking aloud. Common enough that treating it as unknown would bury the
    /// timeline; muted rather than hidden, because on a phone it is usually skipped and
    /// occasionally the most informative thing there.
    Reasoning { text: String },
    /// The agent's plan, as a list rather than as a paragraph about a list. This is the single
    /// most useful thing on the screen when the question is "does it understand the job", and it
    /// arrives as a tool call that would otherwise render as `TodoWrite · {…}`.
    Todo { items: Vec<(String, String)> },
    Error { message: String },
    /// A record we do not model, named by its own `type`. Rendered as a muted line rather than
    /// hidden — a gap the reader can see is honest; a silently dropped row is not.
    Unknown { label: String },
}

/// One line of a summary, and a detail that fits on a phone.
///
/// These bounds are not tidiness. The transcript is written by a program that reads whatever is on
/// the machine, so a tool input can carry a megabyte of file content or a terminal escape sequence,
/// and both of those cross to a phone from here.
const SUMMARY_CHARS: usize = 120;
const DETAIL_CHARS: usize = 2048;

/// How much of a MESSAGE survives, as opposed to a tool's output.
///
/// These shared a cap at 2048, which meant the conversation view could not show the end of a long
/// reply: the agent finished, the pane went still, and the last thing on screen trailed off into
/// an ellipsis mid-sentence with no way to reach the rest. Scrolling did not help, because the
/// text had been cut before it left this machine. A tool's output genuinely wants clipping — it is
/// a log, and the reader wants the shape of it. A message is the thing they came to read.
const PROSE_CHARS: usize = 24_000;

/// How many of the newest messages keep their full length.
///
/// This payload is re-sent every few seconds while a phone is watching, so a whole transcript at
/// full length is not a phone-sized thing to send. Reading happens at the END, so that is where
/// the budget goes: recent messages arrive whole, older ones keep the clip they always had, and
/// what you are actually reading is never the truncated one.
const FULL_PROSE_ROWS: usize = 8;
/// How much of the file's tail to read when the caller does not say. The live transcript of a long
/// session on this machine is 221 MB; reading it whole to show the last twenty rows would stall
/// the bridge every poll.
///
/// **This, not `limit`, is what a reader actually hits.** Measured on that 221 MB transcript: its
/// last 512 KB holds 71 lines, so a `limit` of 300 rows is unreachable there by a factor of five
/// and the reader can see roughly 0.1% of the conversation. Worse, how much 512 KB buys swings
/// about fourfold between files depending on how verbose the tool output happened to be, so the
/// wall arrives at an unpredictable place. A reader who wants more asks for a deeper window.
pub const TAIL_BYTES: u64 = 512 * 1024;

/// The deepest window a client may ask for.
///
/// **8 MB is where the row cap takes over, measured rather than chosen.** Against the 221 MB
/// transcript on this machine, `rows_for_path` at a 300-row limit returns:
///
/// ```text
///   0.5 MB ->  12 rows,  2.8 ms      4 MB -> 212 rows, 17.6 ms
///     1 MB ->  24 rows,  3.6 ms      8 MB -> 300 rows, 27.8 ms   <- limit binds here
///     2 MB ->  67 rows,  6.6 ms     16 MB -> 300 rows, 59.2 ms   <- twice the work, no more rows
/// ```
///
/// Past 8 MB the window stops being what bounds the answer, so a deeper read costs parse time and
/// returns nothing for it. 27.8 ms against a 3-second poll is about a 1% duty cycle, and the
/// client drops back to `TAIL_BYTES` once the reader returns to the live end, so that cost is only
/// paid while somebody is actually reading history.
pub const MAX_DEPTH_BYTES: u64 = 8 * 1024 * 1024;

/// Strip anything that would scramble a phone's layout. Newline and tab survive in detail text
/// because they carry structure; every other control character is removed rather than escaped,
/// since nobody reading a tool summary wants to see `\u{1b}`.
fn clean(s: &str, max: usize) -> String {
    let mut out: String = s
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect();
    out = out.trim().to_string();
    if out.chars().count() > max {
        out = out.chars().take(max.saturating_sub(1)).collect::<String>();
        out.push('…');
    }
    out
}

/// The one thing worth saying about a tool call, in a phone-width line.
///
/// Per tool, because "Bash" alone is useless and the whole input is too much: what a reader wants
/// is the command, the path, the pattern — the argument that identifies THIS call among the twenty
/// like it. Unknown tools fall back to compact JSON, which is ugly and still better than nothing.
fn tool_summary(name: &str, input: &Value) -> String {
    let pick = |k: &str| input.get(k).and_then(|v| v.as_str());
    let salient = match name {
        "Bash" | "BashOutput" => pick("command"),
        "Read" | "Write" | "NotebookEdit" => pick("file_path"),
        "Edit" => pick("file_path"),
        "Grep" => pick("pattern"),
        "Glob" => pick("pattern"),
        "WebFetch" => pick("url"),
        "WebSearch" => pick("query"),
        "Task" | "Agent" => pick("description"),
        "TodoWrite" => None,
        _ => None,
    };
    match salient {
        Some(s) => one_line(s, SUMMARY_CHARS),
        None => match input {
            Value::Null => String::new(),
            other => one_line(&other.to_string(), SUMMARY_CHARS),
        },
    }
}

/// A summary is one line, whatever the input was.
///
/// Commands are routinely multi-line — a heredoc, a shell loop — and truncating at the first
/// newline showed `cd ~/Code/replyguy-web` for a call whose actual work was the forty lines below
/// it. Collapsing runs of whitespace keeps the whole command in view up to the cap, so the summary
/// says what the call DID rather than where it started.
fn one_line(s: &str, max: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    clean(&collapsed, max)
}

/// Unix seconds out of a UTC ISO-8601 stamp, without a date library. A stamp we cannot read yields
/// `None`, which renders as no time rather than as a wrong one.
pub(crate) fn epoch_secs(iso: &str) -> Option<u64> {
    // 2026-08-12T20:50:21.106Z
    let (date, rest) = iso.split_once('T')?;
    let mut d = date.split('-');
    let (y, mo, da): (u64, u64, u64) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    let mut t = rest.trim_end_matches('Z').split(':');
    let (h, mi): (u64, u64) = (t.next()?.parse().ok()?, t.next()?.parse().ok()?);
    let se: u64 = t.next()?.split('.').next()?.parse().ok()?;
    // Years counted from March, so a leap day is the last of its year.
    let (y, m) = if mo > 2 { (y, mo - 3) } else { (y.checked_sub(1)?, mo + 9) };
    let days = y * 365 + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + da.checked_sub(1)?;
    Some((days.checked_sub(719_468)? * 24 + h) * 3600 + mi * 60 + se)
}

/// Bounded, because a written file can be a megabyte and this crosses to a phone.
const CHANGE_CHARS: usize = 1200;

/// The plan out of a `TodoWrite`, if that is what this is.
///
/// Shapes vary by version — `todos` or `items`, `content` or `text` — so each is tried rather than
/// assumed, and anything unrecognised falls through to being an ordinary tool row. A plan we
/// cannot read is not worth a broken one.
fn todo_items(name: &str, input: &Value) -> Option<Vec<(String, String)>> {
    if name != "TodoWrite" {
        return None;
    }
    let arr = input.get("todos").or_else(|| input.get("items"))?.as_array()?;
    let items: Vec<(String, String)> = arr
        .iter()
        .filter_map(|t| {
            let text = t.get("content").or_else(|| t.get("text")).or_else(|| t.get("activeForm"))?.as_str()?;
            let status = t.get("status").and_then(|s| s.as_str()).unwrap_or("pending");
            Some((clean(text, 160), clean(status, 20)))
        })
        .collect();
    (!items.is_empty()).then_some(items)
}

/// What this call changed, for the tools that change things.
///
/// `Edit` carries both halves and is a real diff. `Write` has no before — a new file, or a whole
/// replacement — and saying so with `None` is more honest than inventing an empty string, which a
/// reader would take to mean "the file was empty".
fn change_of(name: &str, input: &Value) -> Option<Change> {
    let get = |k: &str| input.get(k).and_then(|v| v.as_str());
    match name {
        "Edit" => Some(Change {
            before: get("old_string").map(|s| clean(s, CHANGE_CHARS)),
            after: clean(get("new_string")?, CHANGE_CHARS),
        }),
        "Write" => Some(Change { before: None, after: clean(get("content")?, CHANGE_CHARS) }),
        _ => None,
    }
}

/// Text out of a `tool_result`'s content, which is a string on some records and a block list on
/// others. Both shapes are real; neither is documented to us.
fn result_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Claude Code wraps some turns in machinery the human never typed.
pub(crate) fn is_machinery(text: &str) -> bool {
    let t = text.trim_start();
    // `<system-reminder>` is the one that actually cost us. Claude Code files harness injections —
    // session-name hints, tool nudges, memory recalls — as ordinary `user` messages, so they reach
    // here indistinguishable from something the person typed. Measured on a live pane: three of the
    // six rows in the conversation window were reminders and a slash command, which is why the
    // "what is this agent doing" summary read as noise. A window is a budget, and machinery in it
    // is not merely untidy — it is spent instead of the last real exchange.
    //
    // A SLASH COMMAND IS ALSO NOT PROSE. `/compact`, `/clear` and friends are recorded as user
    // messages but they are addressed to the harness, not to the agent; showing one as the human's
    // latest word says the conversation stopped there when it did not.
    t.starts_with("<local-command")
        || t.starts_with("<command-")
        || t.starts_with("<system-reminder")
        || t.starts_with("Caveat: The messages below")
        || is_slash_command(t)
}

/// A bare slash command — `/compact`, `/clear`, `/model sonnet`. Deliberately narrow: only a
/// leading `/` followed by a word, so a message that merely BEGINS with a path (`/Users/... is
/// wrong`) or asks about a command mid-sentence is left alone. Prose that opens with a slash and
/// then keeps going is prose.
fn is_slash_command(t: &str) -> bool {
    let Some(rest) = t.strip_prefix('/') else { return false };
    let mut lines = rest.lines();
    let Some(first) = lines.next() else { return false };
    if lines.next().is_some() {
        return false; // multi-line: somebody is talking, not invoking
    }
    let mut words = first.split_whitespace();
    let Some(verb) = words.next() else { return false };
    verb.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') && words.count() <= 2
}

/// The text between `<tag>` and `</tag>`, if both are there.
fn between<'a>(s: &'a str, tag: &str) -> Option<&'a str> {
    let open = s.find(&format!("<{tag}"))?;
    let from = open + s[open..].find('>')? + 1;
    let to = from + s[from..].find(&format!("</{tag}>"))?;
    Some(s[from..to].trim())
}

/// A person's message with the harness's appended notes taken off.
pub(crate) fn without_reminders(text: &str) -> String {
    let mut out = text.to_string();
    while let (Some(a), Some(b)) = (out.find("<system-reminder>"), out.find("</system-reminder>")) {
        if b < a {
            break;
        }
        out.replace_range(a..b + "</system-reminder>".len(), "");
    }
    out.trim().to_string()
}

/// A `user` record nobody typed, as the row that says what it was. `None` for a person's message.
///
/// Claude Code marks the sender on the record (`origin.kind`), so this asks the record first and
/// reads the text only for records written before that field existed.
fn event_of(v: &Value, text: &str) -> Option<Row> {
    let t = text.trim_start();
    let origin = v["origin"]["kind"].as_str().unwrap_or("");
    // A person may quote any of the markers below; the record saying a person sent it settles it.
    if origin == "human" {
        return None;
    }
    if v["isCompactSummary"].as_bool().unwrap_or(false) || t.starts_with("This session is being continued from") {
        return Some(Row::Event { from: "summary", title: "Context compacted".into(), text: clean(text, DETAIL_CHARS), call: String::new() });
    }
    if origin == "task-notification" || t.starts_with("<task-notification") {
        // `Background command "Build" completed (exit code 0)` reads as `Build finished`.
        let title = between(t, "summary").unwrap_or("A background task finished");
        let title = title.trim_start_matches("Background command ").trim_start_matches("Agent ");
        let title = title.replace('"', "").replace(" completed (exit code 0)", " finished");
        return Some(Row::Event {
            from: "task",
            title: clean(&title, 160),
            text: String::new(),
            call: between(t, "tool-use-id").unwrap_or_default().to_string(),
        });
    }
    if origin == "peer" || t.contains("<agent-message") || t.contains("<teammate-message") {
        let tag = if t.contains("<teammate-message") { "teammate-message" } else { "agent-message" };
        let body = between(t, tag).unwrap_or(t);
        // The hand-back's own first line is addressed to the model, not to a reader.
        let body = body.strip_prefix("[Subagent hand-back]").map_or(body, |r| r.split_once('\n').map_or("", |(_, rest)| rest));
        return Some(Row::Event { from: "agent", title: "Report from another agent".into(), text: clean(body, PROSE_CHARS), call: String::new() });
    }
    // Sent by a script or a schedule through the SDK: a prompt, but not a person's.
    if v["promptSource"].as_str() == Some("sdk") {
        // A leading HTML comment is the sender's own tag for the prompt; it names it better than we can.
        let body = without_reminders(text);
        let (tag, body) = match body.strip_prefix("<!--").and_then(|r| r.split_once("-->")) {
            Some((tag, rest)) => (tag.trim().to_string(), rest.trim().to_string()),
            None => (String::new(), body),
        };
        let title = if tag.is_empty() || tag.chars().count() > 60 { "Prompt from a program".to_string() } else { format!("Program · {tag}") };
        return Some(Row::Event { from: "program", title, text: clean(&body, PROSE_CHARS), call: String::new() });
    }
    if t.starts_with("[Request interrupted") {
        return Some(Row::Event { from: "interrupt", title: "You stopped Claude".into(), text: String::new(), call: String::new() });
    }
    None
}

/// Parse a whole transcript body into rows. Separate from the file read so the selfcheck can drive
/// it with a fixture — the mapping is the part that breaks, and it should be testable without a
/// 188 MB file or a live agent.
pub fn rows_from_str(body: &str, limit: usize) -> Vec<Row> {
    let mut rows: Vec<Row> = parse_marked(body.as_bytes()).into_iter().map(|(_, _, r)| r).collect();

    if limit > 0 && rows.len() > limit {
        rows.drain(..rows.len() - limit);
    }
    // The newest messages keep their full length; everything above them goes back to the clip.
    // Done after the window is chosen, so "newest" means newest in what is actually being sent.
    let mut kept = 0usize;
    for row in rows.iter_mut().rev() {
        let text = match row {
            Row::Assistant { text } | Row::User { text } => text,
            _ => continue,
        };
        kept += 1;
        if kept > FULL_PROSE_ROWS && text.chars().count() > DETAIL_CHARS {
            *text = clean(text, DETAIL_CHARS);
        }
    }
    rows
}

/// Every row a body holds, at full length, each with the offset of the line it came from and
/// that line's timestamp. `rows_from_str` windows and clips these; a history read cuts them into
/// turns, which is what the offsets are for.
///
/// Bytes rather than a string, split on the newline byte, so an offset is an offset into the
/// file whatever the bytes between turn out to be.
fn parse_marked(body: &[u8]) -> Vec<(usize, Option<u64>, Row)> {
    let mut rows: Vec<Row> = Vec::new();
    // One mark per row: rows pushed while reading a line take that line's mark, filled in when
    // the next line begins and once more at the end.
    let mut marks: Vec<(usize, Option<u64>)> = Vec::new();
    let mut mark: (usize, Option<u64>) = (0, None);
    // Where each tool call landed, so its result can resolve it in place. A result whose call we
    // never saw is ignored rather than invented — with a tail read, the call may simply be above
    // the window.
    let mut pending: Vec<(String, usize, Option<u64>)> = Vec::new();

    for raw in body.split(|b| *b == b'\n') {
        marks.resize(rows.len(), mark);
        mark = (raw.as_ptr() as usize - body.as_ptr() as usize, None);
        let line = String::from_utf8_lossy(raw);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            // A truncated final line is normal on a file being appended to as we read it.
            continue;
        };
        let kind = v["type"].as_str().unwrap_or("");
        let content = &v["message"]["content"];
        let at = v["timestamp"].as_str().and_then(epoch_secs);
        mark.1 = at;

        match kind {
            "user" => {
                if let Some(text) = content.as_str() {
                    if let Some(event) = event_of(&v, text) {
                        rows.push(event);
                    } else if !is_machinery(text) && !v["isMeta"].as_bool().unwrap_or(false) {
                        let t = clean(&without_reminders(text), PROSE_CHARS);
                        if !t.is_empty() {
                            rows.push(Row::User { text: t });
                        }
                    }
                    continue;
                }
                for block in content.as_array().into_iter().flatten() {
                    match block["type"].as_str().unwrap_or("") {
                        "tool_result" => {
                            let id = block["tool_use_id"].as_str().unwrap_or_default();
                            let failed = block["is_error"].as_bool().unwrap_or(false);
                            let text = result_text(&block["content"]);
                            if let Some((_, idx, started)) = pending.iter().find(|(pid, _, _)| pid == id) {
                                let took = started.zip(at).map(|(a, b)| b.saturating_sub(a));
                                if let Some(Row::Tool { status, detail, secs, .. }) = rows.get_mut(*idx) {
                                    *status = if failed { ToolStatus::Failed } else { ToolStatus::Ok };
                                    *secs = took;
                                    let d = clean(&text, DETAIL_CHARS);
                                    if !d.is_empty() {
                                        *detail = Some(d);
                                    }
                                }
                            }
                        }
                        "text" => {
                            let raw = block["text"].as_str().unwrap_or("");
                            let t = clean(&without_reminders(raw), PROSE_CHARS);
                            if let Some(event) = event_of(&v, raw) {
                                rows.push(event);
                            } else if !t.is_empty() && !is_machinery(&t) && !v["isMeta"].as_bool().unwrap_or(false) {
                                rows.push(Row::User { text: t });
                            }
                        }
                        _ => {}
                    }
                }
            }
            "assistant" => {
                for block in content.as_array().into_iter().flatten() {
                    match block["type"].as_str().unwrap_or("") {
                        "text" => {
                            let t = clean(block["text"].as_str().unwrap_or(""), PROSE_CHARS);
                            if !t.is_empty() {
                                rows.push(Row::Assistant { text: t });
                            }
                        }
                        "tool_use" => {
                            let id = block["id"].as_str().unwrap_or_default().to_string();
                            let name = clean(block["name"].as_str().unwrap_or("tool"), 60);
                            let summary = tool_summary(&name, &block["input"]);
                            let change = change_of(&name, &block["input"]);
                            if let Some(items) = todo_items(&name, &block["input"]) {
                                rows.push(Row::Todo { items });
                                continue;
                            }
                            pending.push((id.clone(), rows.len(), at));
                            rows.push(Row::Tool {
                                id,
                                name,
                                summary,
                                status: ToolStatus::Running,
                                detail: None,
                                change,
                                secs: None,
                                msg: v["message"]["id"].as_str().unwrap_or_default().to_string(),
                            });
                        }
                        "thinking" => {
                            let t = clean(block["thinking"].as_str().unwrap_or(""), DETAIL_CHARS);
                            if !t.is_empty() {
                                rows.push(Row::Reasoning { text: t });
                            }
                        }
                        // Anything else the model emits: named, not dropped.
                        other if !other.is_empty() => {
                            rows.push(Row::Unknown { label: other.to_string() })
                        }
                        _ => {}
                    }
                }
            }
            // A record with no `message` is bookkeeping, not conversation — measured on a live
            // transcript: `relocated`, `agent-name`, `mode`, `permission-mode`, `last-prompt`,
            // `custom-title`, `ai-title`, `file-history-delta`, `attachment`. Showing those as
            // unknown rows would have made the timeline roughly half noise, which is how a
            // "never drop a line" rule turns into a screen nobody reads. The rule survives where
            // it earns its keep: something that IS a message and that we cannot map still shows.
            other if other.starts_with("api-request") => {}
            other if v.get("message").is_some() => rows.push(Row::Unknown { label: clean(other, 40) }),
            _ => {}
        }
    }
    marks.resize(rows.len(), mark);
    marks.into_iter().zip(rows).map(|((off, at), row)| (off, at, row)).collect()
}

/// The last `limit` rows of a conversation, by id.
///
/// Reads only the tail of the file: transcripts grow without bound and this is polled while a phone
/// is watching. The first line of the window is usually a fragment, and `rows_from_str` drops
/// unparseable lines, so the cost of the cheap read is at most one lost row at the top of a window
/// the reader is scrolling anyway.
///
/// `None` means ONE thing: no file on this machine carries that id. Every other failure happens
/// after the file has been found, and answering those with `None` too made the caller report "no
/// transcript found for this conversation yet" — the single claim we know to be false, because the
/// file is right there and could not be read. A transcript nobody has started and one this process
/// cannot open look identical to a reader and deserve different answers, so the second becomes a
/// row that says so.
pub fn rows_for(chat: &str, limit: usize, depth: u64) -> Option<Window> {
    Some(rows_for_path(&crate::conv::transcript_for(chat)?, limit, depth))
}

/// A slice of a transcript, and enough about the file to say where the slice sits in it.
///
/// `from` is what makes "you have reached the beginning" the HOST's answer rather than the
/// client's guess. The client used to infer it from `rows.len() >= limit`, which is only ever a
/// statement about the row cap — it cannot see the byte window, and the byte window is what binds.
/// `from == 0` means the whole file was read and there is nothing above.
pub struct Window {
    /// Byte offset the window starts at. `0` means the beginning of the file.
    pub from: u64,
    /// The whole file's length, so a reader can be told how far back they have got.
    pub total: u64,
    pub rows: Vec<Row>,
}

/// The rows of a transcript already located, which is where the reading actually happens.
///
/// Separate from `rows_for` so the failure above can be exercised at all: `rows_for` finds its file
/// by searching `~/.claude/projects`, and a check that has to plant a file in the developer's real
/// Claude Code directory to prove anything is a check nobody will keep.
pub(crate) fn rows_for_path(path: &std::path::Path, limit: usize, depth: u64) -> Window {
    match read_tail(path, depth) {
        Ok((from, bytes)) => Window {
            from,
            total: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            rows: rows_from_str(&String::from_utf8_lossy(&bytes), limit),
        },
        Err(e) => Window {
            // A window that could not be read starts nowhere and ends nowhere. Reporting `from: 0`
            // would tell the reader they had reached the beginning, which is the one thing an
            // unreadable file cannot establish.
            from: u64::MAX,
            total: 0,
            rows: vec![Row::Error { message: format!("this conversation could not be read: {e}") }],
        },
    }
}

/// The last `depth` bytes of a file, or the whole of one shorter than that, with the offset it
/// started at.
///
/// **The window always ends at EOF, and that is the property the whole feature rests on.** A
/// window that stopped short could contain a `tool_use` whose `tool_result` lay below it, and that
/// row would render as `Running` for ever — true at the live end, a lie on a page from last week.
/// Growing the window backwards instead of sliding it means the parser never sees a call whose
/// result it cannot reach, so nothing downstream has to reconcile anything.
///
/// Split out so the failures above are one `?`-chain rather than five `.ok()?`s that all mean
/// different things and collapse to the same answer.
fn read_tail(path: &std::path::Path, depth: u64) -> std::io::Result<(u64, Vec<u8>)> {
    use std::io::{Read, Seek, SeekFrom};
    let from = std::fs::metadata(path)?.len().saturating_sub(depth.max(1));
    if from == 0 {
        return Ok((0, std::fs::read(path)?));
    }
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(from))?;
    let mut buf = Vec::new();
    f.take(depth + 1).read_to_end(&mut buf)?;
    Ok((from, buf))
}

/// How far back one step of a history read reaches, and the most one request will scan.
///
/// **Sized from transcripts, not chosen.** A window measured in bytes cannot promise a reader
/// anything, because tool output is nearly all of the bytes. On the eight largest transcripts on
/// the machine this was written on (117 MB to 1 GB), the last ten things the person said lay
/// between 8 and 64 MB from the end, and everything said in those ten turns came to 14 to 45 KB.
/// The 8 MB ceiling of `rows_for` held one to ten of them, and its live window none to two.
///
/// So history is asked for in TURNS and read until it has them. The scan is bounded all the same:
/// a request that cannot find its turns inside the budget returns what it has and where it got
/// to, and the reader asks again from there.
const HISTORY_STEP: u64 = 4 * 1024 * 1024;
const HISTORY_SCAN_MAX: u64 = 128 * 1024 * 1024;
/// The most turns one request returns. A turn carries what was said at full length, so this
/// bounds the payload.
pub const HISTORY_TURNS_MAX: usize = 40;
/// How much of a turn's first line is kept to recognise it by. Claude Code opens a record with
/// the id of the record before it (every one of 344 asks measured across eight transcripts did),
/// so this many bytes name the record.
const HEAD_BYTES: usize = 64;

/// ONE THING THE PERSON ASKED, AND WHAT CAME OF IT.
///
/// The unit a reader thinks in and the unit a supervisor reasons about: what was asked, what the
/// agent said back, and how much work it took. A transcript holds that spread across thousands of
/// lines, nearly all of them tool output; this is the same turn at the size it can be read, kept,
/// or handed to a model whole.
///
/// `from` and `to` are byte offsets into the transcript, which only ever grows. A turn that has
/// ended therefore never changes, and its `from` is an identity: two readers who hold a turn with
/// the same `from` hold the same turn.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Turn {
    /// Where the turn's first line begins, and where the next turn's does (or the read ended).
    pub from: u64,
    pub to: u64,
    /// The first bytes of that first line. What a kept turn is checked against before it is
    /// believed: if the file at `from` no longer begins this way, it is not the file this turn
    /// was read from.
    pub head: String,
    /// When it was asked and when the last record in it was written, in epoch seconds.
    pub at: Option<u64>,
    pub ended: Option<u64>,
    /// What the person said, a block of text to an entry: nearly always one. Kept apart rather
    /// than joined so that these are the very rows `rows_for` draws for the same message, and a
    /// reader holding both can lay one over the other.
    pub asked: Vec<String>,
    /// What the agent said, in order, at full length. The tool calls between are counted below.
    pub said: Vec<String>,
    pub calls: usize,
    pub failed: usize,
    /// Seconds spent inside tool calls: the only durations a transcript states.
    pub secs: u64,
    /// The files it wrote to.
    pub edited: Vec<String>,
    /// The person interrupted it.
    pub stopped: bool,
    /// Nothing was asked after it when it was read, so it may still be going. Never kept.
    pub open: bool,
}

pub fn turn_json(t: &Turn) -> Value {
    serde_json::json!({
        "from": t.from, "to": t.to, "head": t.head, "at": t.at, "ended": t.ended,
        "asked": t.asked, "said": t.said, "calls": t.calls, "failed": t.failed, "secs": t.secs,
        "edited": t.edited, "stopped": t.stopped, "open": t.open,
    })
}

/// Files a person would want to look at, by their endings. An agent often makes these by running
/// something, so no edit names them.
const LOOKED_AT: [&str; 14] =
    ["png", "jpg", "jpeg", "gif", "webp", "svg", "pdf", "html", "md", "txt", "csv", "json", "mp4", "webm"];
const PAGES: [&str; 2] = ["https://claude.ai/artifact/", "https://claude.ai/code/artifact/"];

/// The files of those kinds and the Claude pages an agent's words point at, in the order said.
pub fn mentions(said: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let apart = |c: char| c.is_whitespace() || "()[]<>{}\"'`*|,;“”".contains(c);
    for word in said.iter().flat_map(|s| s.split(apart)) {
        let word = word.trim_end_matches(['.', ':', '!', '?']);
        let page = PAGES.iter().any(|p| word.len() > p.len() && word.starts_with(p));
        // "report.md:12" is a line of report.md.
        let word = if page { word } else { word.split(':').next().unwrap_or("") };
        let file = std::path::Path::new(word)
            .extension()
            .is_some_and(|e| LOOKED_AT.contains(&e.to_string_lossy().to_lowercase().as_str()));
        if (page || file) && !out.iter().any(|o| o == word) {
            out.push(word.to_string());
        }
    }
    out
}

/// The folder a conversation is working in now, which is what a bare file name in it is under.
pub fn folder_of(chat: &str) -> Option<std::path::PathBuf> {
    tail_text(&crate::conv::transcript_for(chat)?, 64 * 1024).lines().rev().find_map(|l| {
        let v: Value = serde_json::from_str(l).ok()?;
        v["cwd"].as_str().map(std::path::PathBuf::from)
    })
}

fn turn_from(v: &Value) -> Option<Turn> {
    let strs = |k: &str| v[k].as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect()).unwrap_or_default();
    Some(Turn {
        from: v["from"].as_u64()?,
        to: v["to"].as_u64()?,
        head: v["head"].as_str()?.to_string(),
        at: v["at"].as_u64(),
        ended: v["ended"].as_u64(),
        asked: strs("asked"),
        said: strs("said"),
        calls: v["calls"].as_u64().unwrap_or(0) as usize,
        failed: v["failed"].as_u64().unwrap_or(0) as usize,
        secs: v["secs"].as_u64().unwrap_or(0),
        edited: strs("edited"),
        stopped: v["stopped"].as_bool().unwrap_or(false),
        open: false,
    })
}

/// The turns that begin inside `region`, oldest first. `base` is the region's offset in the file
/// and `end` where it stops, so every turn knows where it sits.
///
/// Whatever precedes the first ask belongs to a turn that began above the region. It is dropped
/// here rather than guessed at: the read that reaches that turn's first line will hold all of it.
fn turns_in(region: &[u8], base: u64, end: u64) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    let mut asked_on = usize::MAX;
    for (off, at, row) in parse_marked(region) {
        if let Row::User { text } = row {
            // Several blocks of text in one message are one ask.
            if off == asked_on {
                if let Some(t) = turns.last_mut() {
                    t.asked.push(text);
                }
                continue;
            }
            if let Some(t) = turns.last_mut() {
                t.to = base + off as u64;
            }
            asked_on = off;
            let line = &region[off..];
            let head = &line[..line.iter().position(|b| *b == b'\n').unwrap_or(line.len()).min(HEAD_BYTES)];
            turns.push(Turn {
                from: base + off as u64,
                to: end,
                head: String::from_utf8_lossy(head).into_owned(),
                at,
                ended: at,
                asked: vec![text],
                ..Turn::default()
            });
            continue;
        }
        let Some(t) = turns.last_mut() else { continue };
        if at.is_some() {
            t.ended = at;
        }
        match row {
            Row::Assistant { text } => t.said.push(text),
            Row::Tool { status, secs, change, summary, .. } => {
                t.calls += 1;
                t.failed += usize::from(status == ToolStatus::Failed);
                t.secs += secs.unwrap_or(0);
                if change.is_some() && !t.edited.contains(&summary) {
                    t.edited.push(summary);
                }
            }
            Row::Event { from: "interrupt", .. } => t.stopped = true,
            _ => {}
        }
    }
    turns
}

/// Read back from `before` until `turns` asks are in hand, the start of the file is reached, or
/// `budget` bytes have been read. Returns where the reading got to and every turn that begins
/// below that point, oldest first: possibly more than were asked for, since a step holds what it
/// holds, and possibly none, when the budget ran out inside one long turn.
fn scan(
    f: &mut std::fs::File,
    before: u64,
    turns: usize,
    mut step: u64,
    budget: u64,
) -> std::io::Result<(u64, Vec<Turn>)> {
    use std::io::{Read, Seek, SeekFrom};
    // Newest step first; joined once at the end, so that a call and its result are parsed
    // together however the steps happened to fall.
    let mut steps: Vec<Vec<u8>> = Vec::new();
    let mut from = before;
    let mut asks = 0usize;
    while from > 0 && asks < turns && before - from < budget {
        let lo = from.saturating_sub(step);
        f.seek(SeekFrom::Start(lo))?;
        let mut buf = vec![0u8; (from - lo) as usize];
        f.read_exact(&mut buf)?;
        // A step begins mid-line unless it begins the file. That fragment is the end of a line
        // the next step back reads whole, so this one starts after it.
        let cut = if lo == 0 {
            0
        } else {
            // The newline has to leave something after it. A step that holds only the tail of
            // one line ends ON that line's newline, and cutting there would read nothing and
            // stand still for ever.
            match buf.iter().position(|b| *b == b'\n').map(|i| i + 1).filter(|c| *c < buf.len()) {
                Some(c) => c,
                // One line longer than the step: reach further rather than skip it.
                None if step < budget => {
                    step = step.saturating_mul(2);
                    continue;
                }
                None => break,
            }
        };
        let body = buf.split_off(cut);
        let mut on = usize::MAX;
        for (off, _, row) in parse_marked(&body) {
            if matches!(row, Row::User { .. }) && off != on {
                asks += 1;
                on = off;
            }
        }
        steps.push(body);
        from = lo + cut as u64;
    }
    let mut region = Vec::with_capacity(steps.iter().map(Vec::len).sum());
    for s in steps.iter().rev() {
        region.extend_from_slice(s);
    }
    Ok((from, turns_in(&region, from, before)))
}

/// WHERE FINISHED TURNS ARE KEPT: one file per conversation, a turn to a line.
///
/// Kept because a finished turn costs a great deal to find and can never change. Reaching ten
/// turns back in a long transcript means reading tens of megabytes of tool output to recover a
/// few kilobytes of talk; having done that once there is no reason to do it again, and no way for
/// the answer to go stale, since the transcript is only ever appended to.
///
/// It is also the conversation at the size a model can be handed: what was asked, what was said,
/// how much work each took and which files it touched, in order, with nothing else. Something
/// that supervises agents can read this file where it could never read the transcript.
///
/// Lines are only ever added. A turn noted twice is the same turn twice, and the later line wins.
pub fn turn_ledger(chat: &str) -> Option<std::path::PathBuf> {
    Some(crate::sys::paths::home_dir()?.join(".mars").join("turns").join(format!("{chat}.jsonl")))
}

/// Kept turns by where they END, which is how a reader walking backwards asks for them.
fn ledger_read(ledger: &std::path::Path) -> std::collections::HashMap<u64, Turn> {
    std::fs::read_to_string(ledger)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| turn_from(&serde_json::from_str::<Value>(l).ok()?))
        .map(|t| (t.to, t))
        .collect()
}

fn ledger_note(ledger: &std::path::Path, turns: &[Turn]) {
    use std::io::Write;
    if turns.is_empty() {
        return;
    }
    if let Some(dir) = ledger.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // One write for the lot, so two processes noting at once interleave whole lines at worst.
    let lines: String = turns.iter().map(|t| turn_json(t).to_string() + "\n").collect();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(ledger) {
        let _ = f.write_all(lines.as_bytes());
    }
}

/// Does the file still begin, at this turn's offset, the way it did when the turn was read?
fn still_there(f: &mut std::fs::File, t: &Turn) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = vec![0u8; t.head.len()];
    f.seek(SeekFrom::Start(t.from)).is_ok() && f.read_exact(&mut buf).is_ok() && buf == t.head.as_bytes()
}

/// Some turns of a conversation, and where they sit in it.
pub struct History {
    /// Where the oldest turn here begins. `0` means there is nothing above it; otherwise ask for
    /// the turns before this.
    pub from: u64,
    pub before: u64,
    pub total: u64,
    pub turns: Vec<Turn>,
}

/// The `turns` most recent turns that end at byte `before` (at the end of the file when `None`).
/// `None` means what it means for `rows_for`: no file on this machine carries that id.
pub fn history_for(chat: &str, before: Option<u64>, turns: usize) -> Option<std::io::Result<History>> {
    let path = crate::conv::transcript_for(chat)?;
    Some(history_at(&path, turn_ledger(chat).as_deref(), before, turns, HISTORY_STEP, HISTORY_SCAN_MAX))
}

/// `step` and `budget` are arguments so a check can drive every branch with a file of a few
/// kilobytes rather than one of a hundred megabytes.
///
/// A `before` short of the end of the file is taken to be where a turn begins, because that is
/// what a previous answer's `from` is. One that is not costs a kept turn whose end is wrong, which
/// nothing will ever ask for by that end.
pub(crate) fn history_at(
    path: &std::path::Path,
    ledger: Option<&std::path::Path>,
    before: Option<u64>,
    turns: usize,
    step: u64,
    budget: u64,
) -> std::io::Result<History> {
    let total = std::fs::metadata(path)?.len();
    let mut f = std::fs::File::open(path)?;
    let (turns, step) = (turns.max(1), step.max(1));
    let before = before.filter(|b| *b < total);
    let mut cur = before.unwrap_or(total);
    let mut known = ledger.map(ledger_read).unwrap_or_default();
    let mut left = budget;
    // Newest first while walking back; turned round at the end.
    let mut out: Vec<Turn> = Vec::new();
    let note = |known: &mut std::collections::HashMap<u64, Turn>, found: &[Turn]| {
        if let Some(l) = ledger {
            ledger_note(l, found);
        }
        known.extend(found.iter().map(|t| (t.to, t.clone())));
    };

    if before.is_none() {
        // THE TURN STILL OPEN. Only the transcript can say how it stands, so the end of the file
        // is always read, back to the last thing asked. Whatever finished turns that read passes
        // over are noted on the way.
        let (reached, mut found) = scan(&mut f, total, 1, step, left)?;
        left = left.saturating_sub(total - reached);
        let Some(mut last) = found.pop() else {
            return Ok(History { from: reached, before: total, total, turns: Vec::new() });
        };
        note(&mut known, &found);
        last.open = true;
        cur = last.from;
        out.push(last);
    }
    while out.len() < turns && cur > 0 {
        if let Some(t) = known.get(&cur).filter(|t| t.from < cur) {
            if still_there(&mut f, t) {
                cur = t.from;
                out.push(t.clone());
                continue;
            }
        }
        if left == 0 {
            break;
        }
        let (reached, found) = scan(&mut f, cur, turns - out.len(), step, left)?;
        left = left.saturating_sub(cur - reached);
        if found.is_empty() {
            // The budget ran out inside one turn. Say where the reading got to, so the next
            // request carries on from there rather than starting over.
            cur = reached;
            break;
        }
        note(&mut known, &found);
        let take = found.len().min(turns - out.len());
        out.extend(found.into_iter().rev().take(take));
        cur = out.last().map(|t| t.from).unwrap_or(reached);
    }
    out.reverse();
    Ok(History { from: cur, before: before.unwrap_or(total), total, turns: out })
}

/// Rows as the phone receives them. A flat `kind` rather than a nested enum, because the client
/// switches on one field and a wire format that mirrors Rust's enum encoding would make that
/// awkward for no gain.
pub fn rows_json(rows: &[Row]) -> Vec<Value> {
    rows.iter()
        .map(|r| match r {
            Row::User { text } => serde_json::json!({ "kind": "user", "text": text }),
            Row::Assistant { text } => serde_json::json!({ "kind": "assistant", "text": text }),
            Row::Todo { items } => serde_json::json!({
                "kind": "todo",
                "todos": items.iter().map(|(t, st)| serde_json::json!({ "text": t, "status": st })).collect::<Vec<_>>(),
            }),
            Row::Event { from, title, text, call } => serde_json::json!({
                "kind": "event", "from": from, "title": title, "text": text, "call": call,
            }),
            Row::Tool { id, name, summary, status, detail, change, secs, msg } => serde_json::json!({
                "kind": "tool", "id": id, "name": name, "summary": summary, "msg": msg,
                "status": status.as_str(), "detail": detail, "secs": secs,
                "change": change.as_ref().map(|c| serde_json::json!({ "before": c.before, "after": c.after })),
            }),
            Row::Reasoning { text } => serde_json::json!({ "kind": "reasoning", "text": text }),
            Row::Error { message } => serde_json::json!({ "kind": "error", "text": message }),
            Row::Unknown { label } => serde_json::json!({ "kind": "unknown", "text": label }),
        })
        .collect()
}

/// A conversation the captain could bind to a pane: what it is called, and when it was last
/// touched. The title is Claude Code's own — the name the captain set with `/rename` if there is
/// one, else the generated `aiTitle` — which is a far better thing to choose from than a uuid, and
/// reading one bounded window for it costs nothing even on a 200 MB transcript.
///
/// Returns the list AND whether it is scoped to the directory that was asked about, because the
/// fallback below silently changes what the list MEANS. "Conversations from this workspace" and
/// "every conversation on this machine" are different offers, and a reader shown the second while
/// expecting the first will bind a stranger's conversation to their pane and have no way to know.
/// The caller says which one it handed over; only the picker can say it out loud.
pub fn candidates(cwd: Option<&str>, limit: usize) -> (Vec<serde_json::Value>, bool) {
    let want = cwd.map(crate::conv::project_slug);
    let mut found = conversations(want.as_deref(), limit);
    found.retain(|c| !c.left);
    // WIDENED, AND SAID SO. When nothing matches, everything is still a choosable list and an empty
    // one is a dead end, but only the reader can tell a stranger's conversation from theirs.
    if found.is_empty() && want.is_some() {
        return (candidates(None, limit).0, false);
    }
    (found.iter().map(|c| c.json("")).collect(), want.is_some())
}

/// A saved conversation a person had with Claude.
pub(crate) struct Saved {
    chat: String,
    path: std::path::PathBuf,
    /// Claude's name for the folder, which cannot be turned back into a path.
    dir: String,
    cwd: String,
    mtime: u64,
    /// It carried on in another file. Not one to offer, unless Claude is still running it: a
    /// conversation can come back and say nothing new.
    left: bool,
    /// It carried on under this id, and nothing has been said there yet: this is still its file.
    next: Option<String>,
}

impl Saved {
    fn json(&self, why: &str) -> serde_json::Value {
        serde_json::json!({
            "chat": self.chat, "title": title_of(&self.path), "dir": self.dir, "mtime": self.mtime,
            "cwd": self.cwd, "why": why,
        })
    }
}

/// Saved conversations, newest first, in one of Claude's folders or in all of them.
fn conversations(only: Option<&str>, limit: usize) -> Vec<Saved> {
    let Some(home) = crate::sys::paths::home_dir() else { return Vec::new() };
    conversations_in(&home.join(".claude").join("projects"), only, limit)
}

pub(crate) fn conversations_in(root: &std::path::Path, only: Option<&str>, limit: usize) -> Vec<Saved> {
    let mut files: Vec<(u64, std::path::PathBuf, String)> = Vec::new();
    for dir in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = dir.file_name().to_string_lossy().to_string();
        if only.is_some_and(|o| o != name) {
            continue;
        }
        for f in std::fs::read_dir(dir.path()).into_iter().flatten().flatten() {
            let path = f.path();
            if path.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                continue;
            }
            let mtime = f.metadata().and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            files.push((mtime, path, name.clone()));
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files
        .into_iter()
        .filter_map(|(mtime, path, dir)| {
            let chat = path.file_stem()?.to_string_lossy().to_string();
            let (cwd, moved) = crate::session::valid_chat_id(&chat).then(|| real_chat(&path))??;
            let written = |id: &String| {
                let file = format!("{id}.jsonl");
                std::fs::read_dir(root).into_iter().flatten().flatten().any(|d| d.path().join(&file).is_file())
            };
            let left = moved.as_ref().is_some_and(written);
            Some(Saved { chat, path, dir, cwd, mtime, left, next: moved.filter(|_| !left) })
        })
        .take(limit)
        .collect()
}

/// The project a folder belongs to: Claude keeps the separate copies it makes inside the project.
fn project_of(cwd: &str) -> &str {
    cwd.split("/.claude/worktrees/").next().unwrap_or(cwd)
}

/// Under git, so Claude can make a separate copy of it.
pub fn in_git(dir: &std::path::Path) -> bool {
    dir.ancestors().any(|d| d.join(".git").exists())
}

/// Where work can be started: the folders Claude was used in, last used first, or only `one`.
pub fn projects(one: Option<&str>) -> Vec<serde_json::Value> {
    let found = match one {
        Some(p) => vec![(p.to_string(), 0)],
        None => conversations(None, usize::MAX).into_iter().map(|c| (c.cwd, c.mtime)).collect(),
    };
    projects_from(found, &crate::session::claude_folders())
}

/// Whether Claude's settings say this folder, or one above it, was trusted. It makes no separate copy
/// of one that was not. Unknown counts as trusted: Claude still asks for itself.
pub(crate) fn trusted(settings: Option<&Value>, dir: &str) -> bool {
    let Some(all) = settings.and_then(|v| v["projects"].as_object()) else { return true };
    std::path::Path::new(dir).ancestors().any(|d| {
        all.get(&*d.to_string_lossy()).is_some_and(|p| p["hasTrustDialogAccepted"] == true)
    })
}

pub(crate) fn projects_from(found: Vec<(String, u64)>, running: &[String]) -> Vec<serde_json::Value> {
    let settings = crate::sys::paths::home_dir()
        .and_then(|h| std::fs::read_to_string(h.join(".claude.json")).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let mut seen = std::collections::HashSet::new();
    found
        .iter()
        .map(|(cwd, at)| (project_of(cwd), at))
        .filter(|(p, _)| seen.insert(p.to_string()) && std::path::Path::new(p).is_dir())
        .map(|(p, at)| {
            let agents = running.iter().filter(|r| std::path::Path::new(r).starts_with(p)).count();
            serde_json::json!({ "path": p, "at": at, "git": in_git(std::path::Path::new(p)), "agents": agents,
                "trusted": trusted(settings.as_ref(), p) })
        })
        .collect()
}

/// The folder a conversation ran in and the one it carried on as, or `None` when it is not one a
/// person had.
///
/// Most saved files are not. On the machine this was measured on, 676 of 692 were `claude -p`
/// calls, many of them Mars's own, holding copies of the very screens being matched.
fn real_chat(path: &std::path::Path) -> Option<(String, Option<String>)> {
    use std::io::BufRead;
    // A resumed conversation opens with a summary that can run to hundreds of kilobytes.
    const HEAD: u64 = 512 * 1024;
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut cwd = String::new();
    for line in std::io::BufReader::new(std::io::Read::take(file, HEAD)).split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line);
        if !line.contains("\"entrypoint\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(entry) = v["entrypoint"].as_str() else { continue };
        if entry == "sdk-cli" {
            return None;
        }
        cwd = v["cwd"].as_str().unwrap_or("").to_string();
        break;
    }
    // Sent to the background, a conversation carries on in a new file and leaves this copy behind.
    // Words after that mark mean it came back here.
    let (mut said, mut moved) = (false, None);
    for line in tail_text(path, 64 * 1024).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        match v["type"].as_str() {
            Some("user" | "assistant") => (said, moved) = (true, None),
            Some("continued-in") => moved = v["continuedInSessionId"].as_str().map(str::to_string),
            _ => {}
        }
    }
    let empty = !said && len <= 64 * 1024;
    (!empty).then_some((cwd, moved))
}

fn tail_text(path: &std::path::Path, window: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = Vec::new();
    if let Ok(mut f) = std::fs::File::open(path) {
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = f.seek(SeekFrom::Start(len.saturating_sub(window)));
        let _ = f.take(window).read_to_end(&mut buf);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// What a terminal says about itself, for `ranked`.
pub struct Clues<'a> {
    pub cwd: &'a str,
    pub screen: &'a [String],
    /// Conversations other terminals are known to hold.
    pub open: &'a [String],
    /// Each conversation Claude is running, and whether a terminal shows it.
    pub running: std::collections::HashMap<String, bool>,
}

/// Every conversation a person had here, the likeliest for this terminal first, each with why.
///
/// It orders and never decides. Measured on real sessions, the newest nearby was the right one about
/// nine times in ten: good enough to put first, not to link without asking.
pub fn ranked(clues: &Clues) -> Vec<serde_json::Value> {
    rank(conversations(None, 200), clues)
}

pub(crate) fn rank(mut all: Vec<Saved>, clues: &Clues) -> Vec<serde_json::Value> {
    all.retain(|c| !c.left || clues.running.contains_key(&c.chat));
    for c in &mut all {
        if let Some(next) = c.next.take().filter(|n| clues.running.contains_key(n)) {
            c.chat = next;
        }
    }
    let hits = screen_hits(&all, clues.screen);
    let mut rows: Vec<(u8, &Saved, &str)> = all
        .iter()
        .zip(hits)
        .map(|(c, hits)| {
            let open = clues.open.contains(&c.chat);
            let here = c.cwd == clues.cwd;
            let near = here || nearby(clues.cwd, &c.cwd);
            // One matching line is chance: two conversations often share one.
            let (tier, why) = match clues.running.get(&c.chat) {
                _ if hits >= 2 && !open => (0, "Matches this screen"),
                _ if open => (4, "Open in another terminal"),
                Some(true) if near => (1, "On a screen now"),
                Some(_) => (if near { 2 } else { 3 }, "Running now"),
                None if here => (2, "In this folder"),
                None if near => (2, "In a nearby folder"),
                None => (3, ""),
            };
            (tier, c, why)
        })
        .collect();
    rows.sort_by_key(|(tier, c, _)| (*tier, std::cmp::Reverse(c.mtime)));
    rows.into_iter().map(|(_, c, why)| c.json(why)).collect()
}

/// One folder up and three down from there. Not from the home folder, which would be everywhere.
fn nearby(from: &str, to: &str) -> bool {
    let home = crate::sys::paths::home_dir();
    let Some(root) = std::path::Path::new(from).parent() else { return false };
    let root = if root.parent().is_none() || home.as_deref().is_some_and(|h| h.starts_with(root)) {
        std::path::Path::new(from)
    } else {
        root
    };
    std::path::Path::new(to).strip_prefix(root).is_ok_and(|rest| rest.components().count() <= 3)
}

/// What the person and Claude said, without what tools printed: an agent that reads another's
/// terminal has that whole screen in its own transcript, and would match it better than its owner.
fn said(tail: &str) -> String {
    let mut out = String::new();
    for l in tail.lines().filter(|l| l.contains("\"type\":\"user\"") || l.contains("\"type\":\"assistant\"")) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
        let content = &v["message"]["content"];
        let blocks = content.as_array().into_iter().flatten().filter_map(|b| b["text"].as_str());
        for text in content.as_str().into_iter().chain(blocks) {
            out.push_str(text);
            out.push('\n');
        }
    }
    out
}

/// How many lines on the screen are found in each conversation and in no other.
fn screen_hits(all: &[Saved], screen: &[String]) -> Vec<usize> {
    let plain = |s: &str| {
        let words: String = s.chars()
            .map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { ' ' })
            .collect();
        words.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let mut lines: Vec<String> = screen.iter().map(|l| plain(l)).filter(|l| l.len() >= 24).collect();
    lines.sort();
    lines.dedup();
    let mut hits = vec![0; all.len()];
    if lines.is_empty() {
        return hits;
    }
    let texts: Vec<String> = all.iter().take(40).map(|c| plain(&said(&tail_text(&c.path, 1024 * 1024)))).collect();
    for l in &lines {
        let mut found = texts.iter().enumerate().filter(|(_, t)| t.contains(l.as_str())).map(|(i, _)| i);
        if let (Some(i), None) = (found.next(), found.next()) {
            hits[i] += 1;
        }
    }
    hits
}

/// WHICH conversation a pane is showing: the project it belongs to, and its name.
///
/// The timeline could always render the right rows and still not say whose they were, and a
/// transcript of the wrong conversation reads as "my pane stopped updating" rather than as "you
/// are looking at something else". Nothing on this path ever checks that a bound conversation
/// belongs to the pane holding it, so the reader is the last line of defence — and they cannot be
/// that while the surface stays silent about what it picked.
///
/// The directory comes from the transcript's own location rather than from anything the caller
/// believes, which is the point: it is the one fact that can DISAGREE with the pane.
pub fn identity_of(chat: &str) -> Option<(String, String)> {
    let path = crate::conv::transcript_for(chat)?;
    let dir = path.parent()?.file_name()?.to_string_lossy().to_string();
    Some((dir, title_of(&path)))
}

/// The conversation's own title, from the LAST 64 KB.
///
/// Two faults lived here and either one alone hid a rename completely.
///
/// The window was the file's HEAD. A transcript is an APPEND-ONLY log, so its head holds the name
/// the conversation was born with and can never hold any later one: on a 200 MB transcript a
/// `/rename` was invisible forever, and the picker went on offering a name the captain had already
/// replaced. The comment claimed to take "the freshest opinion in that window", which was true and
/// useless — the freshest opinion in the oldest window is still the oldest opinion.
///
/// And `aiTitle` was allowed to win. It is the model's generated summary, rewritten as the
/// conversation drifts; `/rename` writes `customTitle` and `agentName` and deliberately leaves
/// `aiTitle` alone. Last-record-wins therefore handed the host's guess the final say over the
/// captain's answer, which inverts the one rule this surface exists to honour.
///
/// So: read the tail, and let a name a PERSON set outrank one the host guessed regardless of which
/// came last. The tail is the same single `read` the head cost, and a file shorter than the window
/// is read whole.
pub(crate) fn title_of(path: &std::path::Path) -> String {
    // Seeking to a byte offset lands mid-line unless we are at the start of the file; that first
    // partial line fails to parse and is skipped, which is all the trimming it needs.
    let tail = tail_text(path, 64 * 1024);
    let (mut title, mut set_by_hand) = (String::new(), false);
    for line in tail.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        for (key, by_hand) in [("customTitle", true), ("agentName", true), ("aiTitle", false)] {
            if let Some(t) = v.get(key).and_then(|x| x.as_str()).filter(|t| !t.is_empty()) {
                if by_hand || !set_by_hand {
                    title = clean(t, 80);
                    set_by_hand |= by_hand;
                }
            }
        }
    }
    title
}

