//! `mars snapshot` — the deterministic half of the manager.
//!
//! Subscribes to every live session exactly as Rover does, takes one board frame each, and
//! maintains `~/.mars/manager` — a repo laid out session → workspaces → summary. See
//! `docs/layout.md`, which this module writes on first run.
//!
//! OWNERSHIP is the load-bearing rule, because an agent joins this repo later:
//!
//! * this module owns `sessions/**`, `timeline.md`, `archive/**`, `events.jsonl` — the first two
//!   regenerated freely, the last two append-only (`index.json`/`index.md` are gone; the view is
//!   computed on read)
//! * the AGENT owns `memory/**` — never written here, only read
//! * the HUMAN owns `AGENTS.md`, `docs/**`, `policy.md` — scaffolded once, never overwritten
//!
//! Nothing here uses an LLM. That is the point: the whole card pipeline — format, citations,
//! expiry, supersession, rendering on the phone — is proven against content that cannot be
//! wrong, so any bug found is a plumbing bug rather than a judgement one.

use anyhow::Result;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

/// One pane as the board reports it.
#[derive(Clone, Debug)]
pub struct PaneRow {
    pub id: String,
    pub pane_id: String,
    /// Durable workspace id — what per-workspace files are named after, so a reboot does not
    /// re-point them. See `Term::wid`; `pane_id` is the runtime handle for addressing a pane.
    pub wid: String,
    pub name: String,
    pub verdict: String,
    pub kind: String,
    pub why: String,
    pub age_secs: u64,
    pub blocked_prompt: Option<String>,
    /// The pane the engineer is looking at right now. A note about it describes their own screen.
    pub focused: bool,
    /// WHICH conversation this pane is holding, when it is running a coding agent.
    ///
    /// The board has carried this since `board-readership` landed; `PaneRow` had no field for it,
    /// so `parse_board` read the enriched board and dropped it — which is why every snapshot said
    /// `chat: null` and why the agent's only material for an agent pane was the last 20 rendered
    /// lines: the composer, the spinner and the status bar. Chrome, not content.
    pub chat: Option<String>,
    /// What the pane is RUNNING, from the PTY's foreground process group (`claude`, `cargo`, …).
    /// Absent means the pane sits at a prompt — not that nothing is known.
    pub cmd: Option<String>,
    /// What the pane is about: its conversation's title or its last command, else its name.
    pub title: String,
}

#[derive(Clone, Debug)]
pub struct SessionSnap {
    pub name: String,
    pub health: String,
    pub panes: Vec<PaneRow>,
}

/// What a card is about. The pair `(pane, kind)` is a card's identity: one open card per pane per
/// kind, so a pane that stays blocked for six hours produces ONE card, not one per tick.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reflex {
    Blocked,
    Failed,
}

impl Reflex {
    fn slug(self) -> &'static str {
        match self {
            Reflex::Blocked => "blocked",
            Reflex::Failed => "failed",
        }
    }
    fn severity(self) -> &'static str {
        match self {
            Reflex::Blocked => "block",
            Reflex::Failed => "warn",
        }
    }
}

pub fn now_secs() -> u64 {
    crate::worklog::now_secs()
}

/// `2026-07-29T14:22:03Z` — the only timestamp format written anywhere here, so the timeline
/// sorts lexically and a human can read it without converting anything.
pub fn iso(ts: u64) -> String {
    let days = (ts / 86400) as i64;
    let (y, m, d) = civil_from_days(days);
    let rem = ts % 86400;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// Days since the epoch → civil date (Howard Hinnant's algorithm). Local copy so this module
/// does not depend on a date crate for four lines of arithmetic.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A card already on the feed, as parsed back off disk. Only the frontmatter fields the
/// deterministic half needs — the body is never re-read.
#[derive(Clone, Debug)]
pub struct OpenCard {
    pub id: String,
    pub file: PathBuf,
    pub session: String,
    pub pane: String,
    pub kind: String,
    pub severity: String,
    pub headline: String,
    /// Stable, meaningful name. `(session, title)` is a memo's identity — a memo often outlives
    /// the pane that prompted it, which is precisely why it is a memo and not a workspace row.
    pub title: String,
    /// 0–100, what should be READ first. Not the same as severity: a block they already know
    /// about ranks below a warning they have never seen.
    pub priority: u32,
    pub created: u64,
    pub expired: bool,
}

fn front_field(front: &str, key: &str) -> Option<String> {
    front.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
    })
}

/// Split a card file into (frontmatter, body). A file without a well-formed `---` block is not a
/// card; it is still a readable document, which is the whole reason for this format.
pub fn split_front(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("---\n")?;
    let end = rest.find("\n---\n")?;
    Some((&rest[..end], &rest[end + 5..]))
}

/// Is this a memo's name, or is it a command wearing one?
///
/// A memo's filename is not just a label. It travels to the phone as the card's `path`, and the
/// captain's "assign" tap types it into a live shell inside the worker brief — so a name holding
/// `$(…)`, a backtick or a quote is a command, and the captain never sees it, because the card
/// shows the memo's TITLE. The name is chosen by an agent that reads untrusted terminal output.
///
/// `memos.md` already asks for kebab-case, but that is prose an LLM must remember to follow, and
/// the whole premise here is an agent that has been talked into something. Constrain the alphabet
/// at the reader instead: a name outside it is not sanitized, it is simply not a memo, so it never
/// reaches a card. Fails safe — the worst case is an odd file going unlisted.
pub fn safe_memo_name(n: &str) -> bool {
    n.ends_with(".md")
        && !n.starts_with('.')
        && n.len() <= 128
        && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn read_open_cards(feed: &Path) -> Vec<OpenCard> {
    let Ok(rd) = std::fs::read_dir(feed) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        // Any .md in the directory is a memo. The agent names files after their title, so an
        // allowlist of prefixes would silently drop everything it writes.
        let is_card = p.file_name().and_then(|n| n.to_str()).is_some_and(safe_memo_name);
        if !is_card {
            continue;
        }
        let stem = p.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let Ok(text) = std::fs::read_to_string(&p) else { continue };
        let Some((front, _)) = split_front(&text) else { continue };
        out.push(OpenCard {
            // Synthesize from the filename when the frontmatter has no id: an empty id
            // duplicated React keys on the phone, wrote acts as "assign-", and made dismissal
            // identity meaningless. The stem is stable for the file's whole life.
            id: front_field(front, "id").filter(|s| !s.is_empty()).unwrap_or_else(|| stem.clone()),
            file: p,
            session: front_field(front, "session").unwrap_or_default(),
            pane: front_field(front, "pane").unwrap_or_default(),
            kind: front_field(front, "kind").unwrap_or_default(),
            severity: front_field(front, "severity").unwrap_or_default(),
            headline: front_field(front, "headline").unwrap_or_default(),
            title: front_field(front, "title").unwrap_or_else(|| {
                // Pre-title memos fall back to their filename stem, so an older repo still sorts
                // and de-duplicates rather than collapsing every memo onto one empty identity.
                stem.clone()
            }),
            priority: front_field(front, "priority")
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| match front_field(front, "severity").as_deref() {
                    Some("block") => 85,
                    Some("warn") => 60,
                    Some("info") => 30,
                    _ => 10,
                })
                .min(100),
            created: front_field(front, "created_ts").and_then(|s| s.parse().ok()).unwrap_or(0),
            expired: front_field(front, "expired").as_deref() == Some("true"),
        });
    }
    out.sort_by(|a, b| a.created.cmp(&b.created));
    out
}

/// Pull `actions:` out of the frontmatter. Deliberately a small hand-parser rather than a YAML
/// dependency: the shape is fixed, and a card whose actions fail to parse should still render as
/// a readable document with no buttons — never vanish.
/// Two workspace names that mean the same thing.
///
/// Normalised, because the agent writes kebab-case and a human types spaces and capitals.
///
/// This is a NO-OP GUARD, not the suppression rule. It exists so a suggestion to rename a thing to
/// what it is already called never reaches the phone as a card. It was briefly load-bearing —
/// "adoption silences it because the name becomes the record" — which was wrong: a record the next
/// hand-rename erases is not a record. Whether a suggestion has been dealt with is answered by the
/// captain's decision, keyed on the pane id, which is what identifies a workspace across a rename.
fn same_name(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().to_lowercase().replace([' ', '_'], "-");
    norm(a) == norm(b)
}

/// The rename this workspace should be offered, given what it is called now — sanitised, and
/// silent when it would be a no-op. One seam, so it is one thing to read and one thing to assert.
pub fn suggested_rename(current: &str, raw: Option<&str>) -> Option<String> {
    let n = sane_workspace_name(raw?)?;
    (!same_name(&n, current)).then_some(n)
}

/// The whole read path, from a workspace summary's text to the name to offer — so the selfcheck
/// exercises the frontmatter parse rather than only the rule that follows it.
pub fn suggested_rename_of_doc(current: &str, doc: &str) -> Option<String> {
    let front = split_front(doc).map(|(f, _)| f)?;
    suggested_rename(current, front_field(front, "suggested_name").as_deref())
}

/// The workspace's own words — identifiers, file names, commands, jargon — that the manager keeps
/// in `terms:` so Rover's speech recogniser can be told to expect them. One line, comma-separated,
/// brackets optional. Sanitising is the reader's (`speech::hints`); this only splits.
pub fn terms_of_doc(doc: &str) -> Vec<String> {
    let Some(raw) = split_front(doc).and_then(|(f, _)| front_field(f, "terms")) else { return Vec::new() };
    raw.trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|t| t.trim().trim_matches('"').trim().to_string())
        .filter(|t| !t.is_empty())
        .take(30)
        .collect()
}

/// A suggested name fit to send to the phone, or nothing.
///
/// This crosses a trust boundary that is easy to miss: the manager writes this field after reading
/// terminal output, which any program on the machine can write into, and the phone can turn it
/// into a rename with one press. So it is filtered like input rather than trusted like config —
/// control characters out (a pane title is drawn into a TUI), and a length that stays a label.
fn sane_workspace_name(s: &str) -> Option<String> {
    let t: String = s.trim().trim_matches('"').chars().filter(|c| !c.is_control()).collect();
    let t = t.trim().to_string();
    (!t.is_empty() && t.chars().count() <= 40).then_some(t)
}

pub fn parse_actions(front: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut in_actions = false;
    for line in front.lines() {
        if line.starts_with("actions:") {
            in_actions = true;
            continue;
        }
        if in_actions && !line.starts_with("  ") && !line.starts_with("- ") {
            break;
        }
        if !in_actions {
            continue;
        }
        let t = line.trim().trim_start_matches("- ").trim().trim_start_matches('{').trim_end_matches('}');
        let get = |k: &str| -> Option<String> {
            t.split(',').find_map(|kv| {
                let (kk, vv) = kv.split_once(':')?;
                (kk.trim() == k).then(|| vv.trim().trim_matches('"').to_string())
            })
        };
        if let (Some(id), Some(label), Some(keys)) = (get("id"), get("label"), get("keys")) {
            let mut a = serde_json::json!({ "id": id, "label": label, "keys": keys.replace("\\r", "\r") });
            if get("recommended").as_deref() == Some("true") {
                a["recommended"] = serde_json::json!(true);
            }
            out.push(a);
        }
    }
    out
}

/// The brief behind a blocked pane's question: the goal, what is done, and what the choice turns
/// on. All three or nothing — a decision screen missing its tradeoffs is a question without the
/// reason to answer it one way, and the phone falls back to the bare question instead.
pub fn parse_decision(front: &str) -> Option<serde_json::Value> {
    let block: Vec<&str> = front
        .lines()
        .skip_while(|l| !l.starts_with("decision:"))
        .skip(1)
        .take_while(|l| l.starts_with("  "))
        .collect();
    let field = |k: &str| front_field(&block.join("\n"), k).filter(|v| !v.is_empty());
    Some(serde_json::json!({
        "goal": field("goal")?,
        "done": field("done")?,
        "tradeoffs": field("tradeoffs")?,
    }))
}

/// Filesystem mtime in epoch seconds. Cards carry `created` in their frontmatter, but "when was
/// this file last touched" is the filesystem's job and is the honest answer for staleness — a
/// card that was expired in place has a newer mtime than its `created`.
fn mtime_secs(p: &Path) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn human_age(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60),
        _ => format!("{}d{}h", secs / 86400, (secs % 86400) / 3600),
    }
}


/// Write only if the content actually differs.
///
/// Every daemon regenerates the SHARED index, so with three sessions running the file was rewritten
/// roughly every seven seconds regardless of whether anything changed — and a phone polling it
/// re-rendered each time. Nothing downstream can tell "this is new" from "this was rewritten"
/// except by comparing, so the comparison belongs here, once.
/// The path Mars may write for an artifact the AGENT owns.
///
/// Ownership was a convention in a doc, and a convention lost twice: the deterministic pass
/// overwrote `mission_briefing.md` every 60s, and then `workspaces/<pane>.md` every 60s, in both
/// cases erasing minutes of model work with a sentence of arithmetic. Cheap output must never be
/// able to clobber expensive output. Every deterministic write now goes through here, so the
/// suffix is applied by construction rather than remembered.
fn computed(path: PathBuf) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    path.with_file_name(format!("{stem}.computed.md"))
}

fn write_if_changed(path: &Path, body: &str) -> Result<bool> {
    if std::fs::read_to_string(path).is_ok_and(|old| old == body) {
        return Ok(false);
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, body)?;
    Ok(true)
}

/// Write a reflex card. Markdown body, YAML-ish frontmatter — structure in the frontmatter,
/// meaning in the body, so a parse failure degrades to a readable document rather than to nothing.
/// A stable, filename-safe identifier from a workspace name.
fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let t = out.trim_matches('-');
    if t.is_empty() { "workspace".into() } else { t.to_string() }
}

fn write_card(
    feed: &Path,
    id: &str,
    kind: Reflex,
    origin: &str,
    session: &str,
    pane: &PaneRow,
    ts: u64,
) -> Result<()> {
    let (headline, body, actions) = match kind {
        Reflex::Blocked => (
            format!("{} is waiting on a prompt · {}", pane.name, human_age(pane.age_secs)),
            format!(
                "The pane is sitting on a prompt and nothing in it advances until it is answered.\n\n\
                 ```\n{}\n```\n",
                pane.why.trim()
            ),
            "actions:\n  - {id: yes, label: \"Answer y\", keys: \"y\\r\"}\n  - {id: no, label: \"Answer n\", keys: \"n\\r\"}\n",
        ),
        Reflex::Failed => (
            format!("{} failed", pane.name),
            format!("{}\n", pane.why.trim()),
            "",
        ),
    };
    let card = format!(
        "---\n\
         id: {id}\n\
         v: 1\n\
         created: {created}\n\
         created_ts: {ts}\n\
         source: reflex\n\
         actor: mars@{origin}\n\
         severity: {sev}\n\
         origin: {origin}\n\
         session: \"{session}\"\n\
         pane: \"{pane_id}\"\n\
         kind: {kind_slug}\n\
         title: {title}\n\
         priority: {priority}\n\
         headline: \"{headline}\"\n\
         expired: false\n\
         {actions}\
         ---\n\
         {body}",
        created = iso(ts),
        sev = kind.severity(),
        pane_id = pane.pane_id,
        kind_slug = kind.slug(),
        // A reflex memo's title names the situation, not the moment, so re-detecting the same
        // block on a later tick recognises the existing memo instead of adding a second.
        title = format!("{}-{}", slugify(&pane.name), kind.slug()),
        priority = match kind {
            Reflex::Blocked => 85,
            Reflex::Failed => 65,
        },
        headline = headline.replace('"', "'"),
    );
    std::fs::write(feed.join(format!("{id}.md")), card)?;
    Ok(())
}

/// Mark a card expired in place. Cards are otherwise append-only; this flips one field so the
/// renderer can grey it without the file being rewritten or deleted.
fn expire_card(c: &OpenCard, ts: u64) -> Result<()> {
    let text = std::fs::read_to_string(&c.file)?;
    if text.contains("\nexpired: true\n") {
        return Ok(());
    }
    let flipped = text.replacen(
        "\nexpired: false\n",
        &format!("\nexpired: true\nupdated: {}\nupdated_ts: {ts}\n", iso(ts)),
        1,
    );
    std::fs::write(&c.file, flipped)?;
    Ok(())
}

/// The briefing — a deterministic workspace update, rewritten every run.
///
/// Deliberately NOT a model's job. Counting panes by verdict, naming what is blocked and for how
/// long, and saying "nothing needs you" when nothing does are all things arithmetic does better,
/// faster, and without a plan window.

/// A one-line status for a workspace. Deterministic, and deliberately TIME-FREE: the age travels
/// as its own `ageSecs` field for the renderer to format. Embedding it here made the summary churn
/// every tick ("idle · 1m" -> "idle · 2m"), rewriting the file and re-rendering the phone for no
/// new information — the exact failure the design rule against quoting live values describes.
fn workspace_summary(p: &PaneRow) -> String {
    let why = p.why.trim();
    let tail = if why.is_empty() { String::new() } else { format!(" · {why}") };
    match p.verdict.as_str() {
        "blocked" => format!("waiting on input{tail}"),
        "failed" => format!("failed{tail}"),
        "stalled" => format!("stalled{tail}"),
        "running" => format!("running{tail}"),
        "done" => "finished".into(),
        _ if !why.is_empty() => why.to_string(),
        _ => "idle".into(),
    }
}

/// Age, coarsened so prose does not churn. Exact ages belong in a field the renderer formats, not
/// in a sentence: "idle 1m" became "idle 2m" on the next tick, rewriting the file and re-rendering
/// the phone every 20 seconds. Buckets change on a human timescale instead.
fn coarse_age(secs: u64) -> String {
    match secs {
        0..=89 => "just now".into(),
        90..=3599 => format!("{}m", (secs + 30) / 60),
        3600..=86399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// Prose for the phone's briefing typewriter. Purpose-built and plain — a markdown table typed
/// out one character at a time reads as a bug, so the narrative and the document are separate
/// renderings of the same facts rather than one being derived from the other.
fn session_narrative(s: &SessionSnap) -> String {
    use crate::briefing::Verdict;
    crate::facts::brief(s.panes.iter().map(|p| {
        let verdict = match p.verdict.as_str() {
            "blocked" => Verdict::Blocked,
            "failed" => Verdict::Failed,
            "stalled" => Verdict::Stalled,
            "running" => Verdict::Running,
            "done" => Verdict::Done,
            _ => Verdict::Context,
        };
        (verdict, p.title.as_str(), p.why.trim())
    }))
}

fn session_briefing(s: &SessionSnap, _ts: u64) -> String {
    let mut needs: Vec<&PaneRow> = s
        .panes
        .iter()
        .filter(|p| p.verdict == "blocked" || p.verdict == "failed" || p.verdict == "stalled")
        .collect();
    needs.sort_by(|a, b| {
        let rank = |v: &str| match v {
            "blocked" => 0,
            "failed" => 1,
            _ => 2,
        };
        rank(&a.verdict).cmp(&rank(&b.verdict)).then(b.age_secs.cmp(&a.age_secs))
    });
    let running = s.panes.iter().filter(|p| p.verdict == "running").count();
    let idle = s.panes.len() - running - needs.len();

    let mut md = String::new();
    // No timestamp in the body: it is the only thing that changed between ticks, so it alone
    // made the file differ and the phone re-render. `meta.json` carries `updated_ts`.
    md.push_str(&format!("# {} · mission briefing\n\n", s.name));
    if needs.is_empty() {
        md.push_str("**Nothing needs you.**\n\n");
    } else {
        md.push_str(&format!(
            "**{} need{} you**\n\n",
            needs.len(),
            if needs.len() == 1 { "s" } else { "" }
        ));
        for p in &needs {
            let mark = match p.verdict.as_str() {
                "blocked" => "⚠",
                "stalled" => "◔",
                _ => "✗",
            };
            md.push_str(&format!("- {mark} **{}** — {} · {}\n", p.name, p.verdict, coarse_age(p.age_secs)));
            if !p.why.trim().is_empty() {
                md.push_str(&format!("  \n  {}\n", p.why.trim()));
            }
        }
        md.push('\n');
    }
    md.push_str(&format!("{running} running · {idle} idle\n\n## workspaces\n\n"));
    if s.panes.is_empty() {
        md.push_str("_no panes_\n\n");
    } else {
        md.push_str("| workspace | state | age |\n|---|---|---|\n");
        for p in &s.panes {
            md.push_str(&format!("| {} | {} | {} |\n", p.name, p.verdict, coarse_age(p.age_secs)));
        }
        md.push('\n');
    }
    if !s.health.trim().is_empty() {
        md.push_str(&format!("_{}_\n", s.health.trim()));
    }
    md
}

/// Append to the human-readable timeline. One line per event, date-ordered because it is only
/// ever appended. This is the file to open when asking "what actually happened" — no tooling, no
/// parser, no query language.
fn append_timeline(repo: &Path, ts: u64, lines: &[String]) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let path = repo.join("timeline.md");
    let fresh = !path.exists();
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    if fresh {
        f.write_all(b"# Timeline\n\nAppend-only, oldest first. Written by `mars snapshot`.\n\n")?;
    }
    let mut buf = String::new();
    for l in lines {
        buf.push_str(&format!("- `{}` {}\n", iso(ts), l));
    }
    f.write_all(buf.as_bytes())?;
    Ok(())
}

/// Regenerate the aggregate `index.json` from `sessions/**`. The tree is the truth; this is a
/// cache, rebuilt wholesale so it can never drift.
///
/// Bodies and actions are INLINED. Rover reads through a single-slot `fs.read`, so a screenful of
/// cards must be one round trip, not one per card.
/// Agent-written prose, if it is present, non-empty, and still describes the world.
///
/// Freshness is part of the preference, not an afterthought: prose older than `stale_secs` loses
/// to arithmetic, because an eloquent briefing about a board that has since moved is worse than a
/// blunt sentence about the board as it is. This is also the deterministic check that a dead
/// agent cannot go unnoticed — it stops being preferred the moment it stops writing.
/// Read a file another process may be writing right now.
///
/// Read it, then look at the timestamp again: if it moved while we were reading, or the file is
/// only a few milliseconds old, somebody is mid-write — wait a beat and take the second read.
/// The common case pays nothing. This is handled here rather than by asking the agent to write
/// atomically, because a rule in a markdown contract is a request, and this is a guarantee.
fn read_settled(path: &Path) -> Option<String> {
    let before = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let text = std::fs::read_to_string(path).ok()?;
    let after = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let fresh = after.elapsed().map(|d| d < std::time::Duration::from_millis(50)).unwrap_or(false);
    if before == after && !fresh {
        return Some(text);
    }
    std::thread::sleep(std::time::Duration::from_millis(40));
    std::fs::read_to_string(path).ok()
}

/// Strip inline markup from agent prose.
///
/// The briefing is rendered as markdown on the phone, so one stray backtick swallows the rest of
/// a line and a lone asterisk turns the sentence bold. The contract says plain text; this makes
/// it true. Deliberately minimal — emphasis markers and fences only, so ordinary punctuation and
/// anything an em-dash is doing survive untouched.
fn strip_markup(text: &str) -> String {
    text.lines()
        .map(|l| {
            let t = l.trim_start();
            // A leading heading or bullet marker is structure, not content.
            let t = t.strip_prefix("### ").or_else(|| t.strip_prefix("## "))
                .or_else(|| t.strip_prefix("# ")).unwrap_or(t);
            let t = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).unwrap_or(t);
            t.replace("**", "").replace('`', "")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Join lines the author hard-wrapped, keeping blank lines as paragraph breaks.
///
/// The briefing is written into a file, and anything writing prose into a file wraps it at some
/// column. The phone renders it as prose, where those wraps are meaningless — and they arrive as
/// real newlines, so a sentence breaks in the middle for no reason the reader can see. A blank
/// line is a paragraph and is preserved; a single newline is an artifact of the file and is not.
fn unwrap_prose(text: &str) -> String {
    text.split("\n\n")
        .map(|para| {
            para.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|p: &String| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// When did the captain last stop looking at this session? Anything written after that is news to
/// them, however old the wall clock says it is.
///
/// `presence.json` records the attach edge and how long they had been away, so the moment they
/// stopped looking is `since_ts - away_secs` while attached, and `since_ts` itself once they have
/// left. The same record that scopes an arrival run answers this.
fn last_seen_ts(sdir: &Path) -> Option<u64> {
    let p: serde_json::Value = std::fs::read_to_string(presence_path(sdir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())?;
    let since = p["since_ts"].as_u64()?;
    Some(match p["watched"].as_bool() {
        Some(true) => since.saturating_sub(p["away_secs"].as_u64().unwrap_or(0)),
        _ => since,
    })
}

/// Signed agent prose regardless of age, with how old it is.
///
/// Age is no longer a reason to DISCARD. It used to be: anything past 45 minutes was dropped and
/// the phone showed arithmetic instead — so logging in after a night away produced "2 running · 1
/// idle" while a real briefing about that night sat unread on disk. Hiding the good answer to
/// avoid showing an old one is the wrong trade; the fix is to say how old it is.
///
/// The original worry stands and is answered by the label rather than by suppression: a briefing
/// describing a board that has since moved is misleading *if you cannot tell*. The board rows
/// beside it are always current, and the age is now rendered next to the prose.
fn read_agent_prose_aged(path: &Path, ts: u64, plain_only: bool) -> Option<(String, u64)> {
    let body = read_agent_prose(path, ts, u64::MAX, plain_only)?;
    Some((body, ts.saturating_sub(mtime_secs(path))))
}

fn read_agent_prose(path: &Path, ts: u64, stale_secs: u64, plain_only: bool) -> Option<String> {
    let age = ts.saturating_sub(mtime_secs(path));
    if age > stale_secs {
        return None;
    }
    let text = read_settled(path)?;
    // The agent SIGNS what she writes. Authorship used to be inferred from how recently the file
    // was touched, and freshness is not authorship: an older daemon still writing this path
    // produced a recent mtime, so its deterministic markdown reached the phone stamped "agent" —
    // the provenance mark telling the exact lie it exists to prevent. An unsigned file is
    // somebody else's, and falls back to arithmetic.
    let (front, body) = split_front(&text)?;
    if front_field(front, "source").as_deref() != Some("agent") {
        return None;
    }
    let body = body.to_string();
    let body: String = body
        .lines()
        .skip_while(|l| l.trim().is_empty() || l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    // Only the briefing must be plain: it renders as markdown on a glance surface, where a
    // stray backtick swallows a line. A workspace note is read deliberately, and its bullets and
    // bolded recommendation are the point.
    let body = if plain_only { unwrap_prose(&strip_markup(body.trim())) } else { body.trim().to_string() };
    let body = body.trim();
    (!body.is_empty()).then(|| body.to_string())
}

/// The whole manager view, computed from the tree at the moment it is asked for.
///
/// Nothing is stored. `index.json` used to hold this, rewritten by every daemon on a 60s timer
/// and polled by the phone on a 4s one — two clocks, neither related to when the data changed.
/// Every serious bug in this module came from that: daemons on different builds overwrote each
/// other's schema, the phone read a copy forty minutes stale, and authorship had to be guessed
/// because the view was assembled by someone other than the writer.
///
/// Reading is cheap because it only opens what the phone needs — a briefing, a workspace summary
/// and a memo per workspace, a few dozen small files. The bulk (snapshots, inbox, receipts) is
/// the agent's raw material and is never opened here, so this cost is bounded by how many
/// workspaces exist rather than by how long the machine has been running.
pub fn view(repo: &Path, ts: u64, stale_secs: u64) -> serde_json::Value {
    let all = read_all_sessions();
    let computed: Vec<(String, String)> =
        all.iter().map(|s| (s.name.clone(), session_briefing(s, ts))).collect();
    let briefs: &[(String, String)] = &computed;
    let sessions: &[SessionSnap] = &all;
    // Scan the TREE, not just the sessions this process just wrote: each session's daemon owns
    // its own subtree, so an index built from one process's view would omit the others. The
    // directory is the truth; this is a cache of it.
    // Scan ~/.mars/sessions/*/meta.json: every session, at its CURRENT name, whichever daemon
    // wrote it. An index built from one process's view would omit the others.
    let mut dirs: Vec<(String, PathBuf)> = sessions_root()
        .and_then(|r| std::fs::read_dir(r).ok())
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .filter_map(|p| {
                    let meta: serde_json::Value =
                        serde_json::from_str(&std::fs::read_to_string(p.join("meta.json")).ok()?).ok()?;
                    let name = meta["name"].as_str()?.to_string();
                    // Same filter as read_all_sessions: this scan feeds `briefs` directly, so
                    // leaving it unfiltered let every dead session back into the view.
                    session_is_live(&name).then_some((name, p))
                })
                .collect()
        })
        .unwrap_or_default();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all: Vec<(String, String)> = dirs
        .iter()
        .map(|(n, dir)| {
            let b = briefs
                .iter()
                .find(|(bn, _)| bn == n)
                .map(|(_, b)| b.clone())
                .or_else(|| std::fs::read_to_string(dir.join("mission_briefing.md")).ok())
                .unwrap_or_default();
            (n.clone(), b)
        })
        .collect();
    if all.is_empty() {
        all = briefs.to_vec();
    }
    let briefs: &[(String, String)] = &all;
    let mut cards: Vec<serde_json::Value> = Vec::new();
    for (_name, dir) in &dirs {
        // The DIRECTORY id rides on every card: it is the durable session identity (names are
        // renamed, dirs are not), and it is what the bridge scopes a phone's view by.
        let dir_id = dir.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        let dir = dir.join("memos");
        for c in read_open_cards(&dir) {
            let text = std::fs::read_to_string(&c.file).unwrap_or_default();
            let (front, body) = split_front(&text).unwrap_or(("", ""));
            cards.push(serde_json::json!({
                "id": c.id,
                "dir": dir_id,
                "path": c.file.to_string_lossy(),
                "title": c.title, "priority": c.priority,
                "severity": c.severity, "headline": c.headline, "session": c.session,
                "pane": c.pane, "kind": c.kind, "created_ts": c.created, "expired": c.expired,
                // Three different times, because they answer three different questions:
                // created = when the judgement was made, updated = when it last changed,
                // mtime = what the filesystem says, which is the one that cannot be forged.
                "updated_ts": front_field(front, "updated_ts").and_then(|s| s.parse::<u64>().ok()),
                "mtime": mtime_secs(&c.file),
                "body": body.trim(), "actions": parse_actions(front),
                // The id survives a rewrite; the words do not. A dismissal has to be able to say
                // WHICH version was dismissed, or the log records a verdict on text nobody saw.
                "version": version_of(&format!("{}\u{1}{}", c.headline, body.trim())),
            }));
        }
    }
    // Ordered by PRIORITY — what should be read first — not by severity. A block the engineer
    // already knows about ranks below a warning they have never seen, and only the agent knows
    // the difference. Expired memos sink regardless; ties break most-recent-first.
    cards.sort_by(|a, b| {
        a["expired"].as_bool().unwrap_or(false).cmp(&b["expired"].as_bool().unwrap_or(false))
            .then(b["priority"].as_u64().unwrap_or(0).cmp(&a["priority"].as_u64().unwrap_or(0)))
            .then(b["created_ts"].as_u64().unwrap_or(0).cmp(&a["created_ts"].as_u64().unwrap_or(0)))
    });
    let (runs_ok, runs_total, timing) = run_tally(repo);
    let index = serde_json::json!({
        "generated": iso(ts), "generated_ts": ts,
        "sessions": briefs.iter().map(|(n, b)| {
            let snap = sessions.iter().find(|s| &s.name == n);
            let dir = dirs.iter().find(|(dn, _)| dn == n).map(|(_, d)| d.clone());
            // Arithmetic first — it is always available and is the floor nothing can fall below.
            let computed = snap.map(session_narrative).unwrap_or_else(|| {
                // A session another daemon owns: reuse the prose already in its briefing
                // rather than inventing a second source of truth.
                b.lines().find(|l| l.contains("need") || l.contains("Nothing needs"))
                    .map(|l| l.replace("**", "").trim().to_string())
                    .unwrap_or_default()
            });
            // …then prefer the agent, but only while its prose is FRESHER than the ground truth
            // it describes. An eloquent briefing about a board that has since moved is worse
            // than a blunt sentence about the board as it is.
            // Prefer what the agent actually wrote, at ANY age. Arithmetic is the floor for when
            // she has written nothing at all — not a replacement for prose that got old.
            let agent = dir.as_ref()
                .and_then(|d| read_agent_prose_aged(&d.join("mission_briefing.md"), ts, true));
            let seen = dir.as_ref().and_then(|d| last_seen_ts(d));
            let (narrative, narrative_source, age, fresh_to_them) = match agent {
                Some((a, age)) => {
                    // "New to me" beats "recent". A briefing written six hours ago, while they
                    // were asleep, is news; one written five minutes before they last looked is
                    // not, however fresh the clock calls it.
                    let news = seen
                        .map(|s| mtime_secs(&dir.as_ref().unwrap().join("mission_briefing.md")) > s)
                        .unwrap_or(true);
                    (a, "agent", Some(age), news)
                }
                None => (computed, "computed", None, true),
            };
            // The briefing had no identity at all: it reached the phone as prose plus a source
            // label, so nothing could ever point at the words somebody actually read.
            let narrative_version = version_of(&narrative);
            serde_json::json!({
                "name": n,
                "dir": dir.as_ref().and_then(|d| d.file_name().map(|x| x.to_string_lossy().to_string())),
                "briefing": b,
                "narrative": narrative,
                "narrativeSource": narrative_source,
                "narrativeVersion": narrative_version,
                // How old the prose is, and whether it postdates their last look. The phone
                // renders the first and uses the second to decide whether to type it out again —
                // re-animating a briefing somebody already read is the tell of a dumb screen.
                "narrativeAgeSecs": age,
                "narrativeIsNews": fresh_to_them,
                "path": dir.as_ref()
                    .map(|d| d.join("mission_briefing.md").to_string_lossy().to_string())
                    .unwrap_or_default(),
                "workspaces": snap.map(|s| s.panes.iter().map(|p| {
                    // Per FIELD, not per document: a garbled workspace summary costs that one
                    // workspace its prose and nothing else.
                    let w = dir.as_ref()
                        .and_then(|d| read_agent_prose_aged(&d.join("workspaces").join(format!("{}.md", p.wid)), ts, false));
                    // Two FIELDS, not one. The ticker ("running · 5m") and the agent's note are
                    // different kinds of thing on different clocks — one is arithmetic that must
                    // always be current, the other is judgement that may be minutes old or absent.
                    // Sharing a field meant whichever wrote last erased the other, so a live
                    // status could silently replace a considered note and vice versa.
                    // An EMPTY summary is not a neutral default — the phone reads it as "the
                    // daemon has not answered", waits a grace period, and then spends a model
                    // call asking for one itself. Every 4-second poll re-ran that, so a stale
                    // note produced a summary that changed wording every few seconds. Falling
                    // back to the deterministic status line instead is stable, current and free.
                    let (summary, summary_source, summary_age) = match w {
                        Some((text, age)) => (text, "agent", Some(age)),
                        None => (workspace_summary(p), "computed", None),
                    };
                    // The `Do` block, as buttons rather than as a sentence to retype. Read from
                    // frontmatter with the SAME parser memos use — the format was already proven
                    // there, and a second one would be a second thing to get wrong.
                    let front = dir.as_ref()
                        .and_then(|d| std::fs::read_to_string(
                            d.join("workspaces").join(format!("{}.md", p.wid))).ok())
                        .and_then(|t| split_front(&t).map(|(f, _)| f.to_string()));
                    let actions = front.as_deref().map(parse_actions).unwrap_or_default();
                    let decision = front.as_deref().and_then(parse_decision);
                    // A name the workspace has earned. Dropped when it matches what the pane is
                    // already called — which is what happens the run after the captain adopts it,
                    // and is why adoption silences this without anything having to remember it.
                    let suggested = suggested_rename(
                        &p.name,
                        front.as_deref().and_then(|f| front_field(f, "suggested_name")).as_deref(),
                    );
                    serde_json::json!({
                        "pane": p.pane_id, "name": p.name, "verdict": p.verdict,
                        // Durable, so a decision the captain records about this workspace is
                        // still about it after a reboot. `pane` addresses; `wid` identifies.
                        "wid": p.wid,
                        "kind": p.kind, "ageSecs": p.age_secs,
                        "status": workspace_summary(p),
                        "summary": summary,
                        // Was hardcoded "agent" even when the summary was empty or computed —
                        // the provenance mark, whose only job is honesty, asserting authorship
                        // of a string the agent never wrote.
                        "summarySource": summary_source,
                        "summaryAgeSecs": summary_age,
                        "summaryVersion": version_of(&summary),
                        "actions": actions,
                        "decision": decision,
                        "suggestedName": suggested,
                    })
                }).collect::<Vec<_>>()).unwrap_or_default(),
            })
        }).collect::<Vec<_>>(),
        "agentStaleSecs": stale_secs,
        "agentRuns": { "ok": runs_ok, "total": runs_total, "timing": timing },
        "agentEnabled": agent_enabled(repo),
        // AUTONOMY, AS TWO FACTS RATHER THAN ONE. The phone needs both: `autopilot` is the grant
        // in the human-owned policy file and the phone cannot write it; `autopilotPaused` is the
        // stop, which it can. Collapsing them into one boolean would leave the switch unable to
        // say why it is off, and "off because you paused it" and "off because nobody turned it
        // on" need different words and offer different actions.
        "autopilot": read_policy(repo).autopilot,
        "autopilotPaused": autopilot_paused(repo),
        // WHICH CONVERSATION THE MANAGER IS HAVING. It is a Claude session like any other — the
        // only reason it has never been visible is that nobody looked it up. Sent as one string
        // rather than as a board row: the host states the fact, and a client decides whether its
        // reader wants to see it. A row pushed at every client would appear on ones that predate
        // the setting meant to gate it.
        "agentChat": crate::conv::newest_for_dir(repo).map(|(id, _)| id),
        "agentChatAt": crate::conv::newest_for_dir(repo).map(|(_, at)| at),
        "memos": cards,
    });
    // Temp + rename: atomic on POSIX, so a reader never sees half an index even when two
    // daemons refresh it in the same instant. Last writer wins, and both are correct because
    // the index is derived from the tree.
    index
}


/// Read one board frame from a live session by subscribing exactly as Rover does.
fn board_of(session: &str) -> Option<SessionSnap> {
    parse_board(&board_json(session)?)
}

/// The session's board as its daemon has it now.
pub fn board_json(session: &str) -> Option<String> {
    let path = crate::session::socket_path(session).ok()?;
    let stream = crate::sys::control::connect(&path).ok()?;
    let mut w = stream.try_clone().ok()?;
    crate::session::write_frame(&mut w, &crate::session::ClientFrame::Subscribe).ok()?;
    let read = stream.try_clone().ok()?;
    read.set_read_timeout(Some(std::time::Duration::from_millis(400))).ok()?;
    let mut r = BufReader::new(read);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut buf = String::new();
    while std::time::Instant::now() < deadline {
        let _ = r.read_line(&mut buf);
        while let Some(nl) = buf.find('\n') {
            let line: String = buf.drain(..=nl).collect();
            if let Ok(crate::session::ServerFrame::Board { json }) =
                serde_json::from_str::<crate::session::ServerFrame>(line.trim())
            {
                return Some(json);
            }
        }
    }
    None
}

fn parse_board(json: &str) -> Option<SessionSnap> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let panes = v["rows"]
        .as_array()?
        .iter()
        .map(|r| PaneRow {
            id: r["id"].as_str().unwrap_or_default().to_string(),
            pane_id: r["paneId"].as_str().unwrap_or_default().to_string(),
            // Durable identity. Falls back to the runtime handle for a board from a daemon that
            // predates ids — which reads exactly as before rather than filing everything under "".
            wid: r["wid"].as_str().filter(|w| !w.is_empty()).unwrap_or_else(
                || r["paneId"].as_str().unwrap_or_default()
            ).to_string(),
            name: r["name"].as_str().unwrap_or_default().to_string(),
            verdict: r["verdict"].as_str().unwrap_or("idle").to_string(),
            kind: r["kind"].as_str().unwrap_or("terminal").to_string(),
            why: r["why"].as_str().unwrap_or_default().to_string(),
            age_secs: r["ageSecs"].as_u64().unwrap_or(0),
            blocked_prompt: r["blocked"]["prompt"].as_str().map(|s| s.to_string()),
            focused: r["focused"].as_bool().unwrap_or(false),
            // Both already on the wire. Read them, or the manager keeps judging an agent pane by
            // its spinner.
            chat: r["chat"].as_str().filter(|s| !s.is_empty()).map(String::from),
            cmd: r["cmd"].as_str().filter(|s| !s.is_empty()).map(String::from),
            title: [&r["facts"]["title"], &r["name"]]
                .into_iter()
                .find_map(|v| v.as_str().filter(|s| !s.is_empty()))
                .unwrap_or_default()
                .to_string(),
        })
        .collect();
    Some(SessionSnap {
        name: v["session"].as_str().unwrap_or_default().to_string(),
        health: v["health"].as_str().unwrap_or_default().to_string(),
        panes,
    })
}


// ── Versions and events: what was shown, and what the human did about it ─────────────────
//
// Every artifact the manager writes is OVERWRITTEN in place. That is right for the live copy, and
// it makes one question unanswerable: when somebody dismissed a memo, what did it actually say?
// Looking it up afterwards returns the CURRENT text, which is the text they never read.
//
// So each rendered artifact carries a version — a hash of the exact words — and every recorded
// action echoes the version it was looking at. The phone stamps it at the moment of the tap; the
// host never reconstructs it from a clock. An action and its cause are then joined by an identity
// neither side can change afterwards, which is the only kind of join that survives a rewrite.

/// Content id for a piece of prose. FNV-1a over the bytes: stable across processes and machines,
/// unlike any hasher whose seed is randomised per run, and short enough to sit in a JSON field.
pub fn version_of(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.trim().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn events_path(repo: &Path) -> PathBuf {
    repo.join("events.jsonl")
}

/// Append one thing that happened. Append-only, one line, never rewritten.
///
/// Two shapes go in here and they are deliberately the same file. An IMPRESSION says a memo was
/// put in front of somebody; an ACTION says what they did about it. Without impressions the log
/// cannot tell "they ignored it" from "they never saw it" — opposite facts that both appear in an
/// action log as silence, and reading one as the other would tune the manager backwards.
pub fn record_event(kind: &str, ts: u64, fields: serde_json::Value) {
    let Some(repo) = repo_dir() else { return };
    let mut v = serde_json::json!({ "at": iso(ts), "at_ts": ts, "kind": kind });
    if let (Some(o), Some(extra)) = (v.as_object_mut(), fields.as_object()) {
        for (k, val) in extra {
            if !val.is_null() {
                o.insert(k.clone(), val.clone());
            }
        }
    }
    let _ = std::fs::create_dir_all(&repo);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(events_path(&repo)) {
        let _ = writeln!(f, "{v}");
    }
}

/// The same, driven straight from a phone frame. Copies only the fields we know how to read, so
/// a client cannot grow the schema by sending extra keys.
pub fn record_client_event(kind: &str, v: &serde_json::Value, ts: u64) {
    record_event(kind, ts, serde_json::json!({
        "session":  v.get("session").and_then(|x| x.as_str()),
        "target":   v.get("id").and_then(|x| x.as_str()),
        // What the words actually said when they were read. Without this the log points at a
        // memo whose text has since been rewritten by a later run.
        "version":  v.get("version").and_then(|x| x.as_str()),
        "briefing": v.get("briefingVersion").and_then(|x| x.as_str()),
        "pane":     v.get("paneId").and_then(|x| x.as_str()),
        // How long it sat on screen before they acted. Answered in 8 seconds and answered after
        // six hours are the same event in every other field, and completely different facts.
        "shown_secs": v.get("shownSecs").and_then(|x| x.as_u64()),
        // A proposed next step: which one, and what it was proposed FOR. Together with
        // `act` vs `act_dismiss` this is the training signal — over time it says which
        // kinds of suggestion get taken and which get waved away, which is the only
        // evidence that can make the next set better.
        "action":   v.get("actionId").and_then(|x| x.as_str()),
        "label":    v.get("label").and_then(|x| x.as_str()),
        "q":        v.get("q").and_then(|x| x.as_str()),
        "secs":     v.get("secs").and_then(|x| x.as_u64()),
    }));
}

// ── Presence: when the captain was last actually looking ─────────────────────────────────
//
// The briefing is written on the AGENT's clock. What you read at 09:00 describes whatever the
// last run happened to see, because each run only reports what changed since the previous one —
// so a fact from 02:00 has already been overwritten by one from 07:00 and the night is gone.
//
// These two clocks were never the same clock, and only one of them is yours.
//
// `presence.json` records the one thing the daemon knows and nobody else does: whether a phone is
// attached right now, and when that last changed. It is written ONLY by the session loop that
// owns the socket — one writer, its own file, no lock — and read only here.

fn presence_path(sdir: &Path) -> PathBuf {
    sdir.join("presence.json")
}

/// A phone attached, or dropped. Called on the EDGE only, by the daemon that owns the session.
///
/// `away_secs` is computed here, at the transition, rather than derived later from two
/// timestamps by whoever happens to ask — the process that watched the gap is the only one that
/// can sign for how long it was.
/// Is somebody looking at this session right now?
///
/// Gate 4 of the notification rules, and the one that decides whether an interrupt is an interrupt
/// at all: telling you about a pane you are already watching is noise with a buzz attached.
/// Unknown reads as NOT watched — a session with no presence file has never been looked at, which
/// is the case where a notice is most likely to be wanted.
pub fn presence_watched(session_name: &str) -> bool {
    let Some(sdir) = existing_session_dir(session_name) else { return false };
    std::fs::read_to_string(presence_path(&sdir))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|p| p["watched"].as_bool())
        .unwrap_or(false)
}

pub fn mark_presence(session_name: &str, watched: bool, ts: u64) {
    let Some(sdir) = existing_session_dir(session_name) else { return };
    let path = presence_path(&sdir);
    let prior: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    // Away only means something on the way IN, and only when the prior state was genuinely
    // "nobody watching". Anything else is zero rather than a guess.
    let away = if watched && prior["watched"].as_bool() == Some(false) {
        ts.saturating_sub(prior["since_ts"].as_u64().unwrap_or(ts))
    } else {
        0
    };
    let body = serde_json::json!({
        "watched": watched,
        "since": iso(ts), "since_ts": ts,
        "away_secs": away,
    });
    if let Ok(txt) = serde_json::to_string_pretty(&body) {
        let _ = std::fs::write(&path, txt);
    }
}

/// A phone that has just attached after a real absence.
#[derive(Clone, Debug)]
pub struct Arrival {
    pub session_id: String,
    pub away_secs: u64,
    /// Snapshot-filename floor to re-offer from: everything written since they stopped looking.
    pub after: String,
}

/// Is somebody looking who was not looking a moment ago, and were they gone long enough for the
/// answer to have changed?
///
/// The threshold is the cadence floor itself, and deliberately not a new knob: below it, the
/// briefing they are holding is the one this run would write again.
fn arrival(repo: &Path, sessions: &[SessionSnap], floor_secs: u64) -> Option<Arrival> {
    let state: serde_json::Value = std::fs::read_to_string(repo.join("memory/agent.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    for s in sessions {
        let Some(sdir) = existing_session_dir(&s.name) else { continue };
        let id = sdir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let p: serde_json::Value = std::fs::read_to_string(presence_path(&sdir))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if p["watched"].as_bool() != Some(true) {
            continue;
        }
        let at = p["since_ts"].as_u64().unwrap_or(0);
        let away = p["away_secs"].as_u64().unwrap_or(0);
        if at == 0 || away < floor_secs {
            continue;
        }
        // Already answered. The attach stays true for as long as they hold the phone, so
        // without this the same arrival would re-fire on every tick of a long glance.
        if state["arrived"][&id].as_u64() == Some(at) {
            continue;
        }
        return Some(Arrival {
            session_id: id,
            away_secs: away,
            // Filenames are ISO timestamps, so the floor is just the moment they left, spelled
            // the way the directory spells it. No index, no parse.
            after: iso(at.saturating_sub(away)).replace(':', "-"),
        });
    }
    None
}

// ── The agent inbox ──────────────────────────────────────────────────────────────────────
//
// Snapshots are ground truth: deterministic, append-only, never model-touched. The agent reads
// them in batches. `memory/cursor.json` maps a session id to the last snapshot FILENAME it
// consumed — filenames are ISO timestamps, so "unconsumed" is a lexicographic comparison and
// needs no parsing. Advancing the cursor is the agent's job, so a crashed run re-reads rather
// than skips.

/// Snapshot filenames under a session dir that the agent has not consumed, oldest first.
/// Did this snapshot record a MATERIAL change?
///
/// Absent `novelty` reads as material, deliberately. The field arrived after these files did, and
/// an unknown reason is not a reason to skip — treating it as "no news" would silently swallow
/// every snapshot written before the upgrade, which is the failure this whole gate exists to make
/// visible rather than to cause.
fn snapshot_is_material(sdir: &Path, name: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(sdir.join("snapshots").join(name)) else {
        return true;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return true };
    match v.get("novelty") {
        Some(n) => n["material"].as_bool().unwrap_or(true),
        None => true,
    }
}

fn snapshots_after(sdir: &Path, after: Option<&str>) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(sdir.join("snapshots")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            if !n.ends_with(".json") {
                return None;
            }
            match after {
                Some(a) if n.as_str() <= a => None,
                _ => Some(n),
            }
        })
        .collect();
    names.sort();
    names
}

/// The one open batch, if there is one. Never more than a single file: a second open batch is
/// how a slow agent turns a busy period into a queue of disconnected wake-ups.
fn open_batch(repo: &Path) -> Option<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(repo.join("inbox"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with("batch-") && n.to_string_lossy().ends_with(".json"))
                .unwrap_or(false)
        })
        .collect();
    found.sort();
    found.into_iter().next()
}

/// Compose (or extend) the batch the agent will work. Returns the batch path when there is
/// anything to do, `None` when every session is already consumed — the common, quiet case.
///
/// A session's entry carries the snapshot filenames rather than their contents: the agent has a
/// filesystem and the batch stays small enough to re-read cheaply on every merge.
pub fn compose_batch(
    repo: &Path,
    sessions: &[SessionSnap],
    ts: u64,
    arrival: Option<&Arrival>,
) -> Result<Option<PathBuf>> {
    let cursor: serde_json::Value = std::fs::read_to_string(repo.join("memory/cursor.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));

    let mut entries: Vec<serde_json::Value> = Vec::new();
    for s in sessions {
        let Some(sdir) = existing_session_dir(&s.name) else { continue };
        let id = sdir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let mut after = cursor.get(&id).and_then(|v| v.as_str()).map(String::from);
        let mut away: Option<u64> = None;
        if let Some(a) = arrival.filter(|a| a.session_id == id) {
            // Re-offer everything since they stopped looking, INCLUDING snapshots the agent has
            // already consumed. The cursor answers "what has the agent read"; this answers "what
            // did the captain miss". Those are two different questions and the cursor was only
            // ever an answer to the first one.
            if after.as_deref().map(|c| a.after.as_str() < c).unwrap_or(true) {
                after = Some(a.after.clone());
            }
            away = Some(a.away_secs);
        }
        let pending = snapshots_after(&sdir, after.as_deref());
        // EXISTENCE STOPS BEING THE TEST.
        //
        // A run over nothing but detail-triggered snapshots is a run about a progress bar: the
        // board has not moved, and 140 seconds of model time goes to establishing that. Now that
        // each snapshot records WHY it was written, the batch can drop the ones that say
        // "nothing material".
        //
        // An arrival still offers everything, unfiltered — "what did I miss" is a different
        // question from "what changed", and answering the first one needs the detail.
        //
        // Snapshots written before `novelty` existed are treated as material: an unknown reason
        // is not a reason to skip, and a silent downgrade would hide the whole backlog.
        let offered: Vec<String> = if away.is_some() {
            pending.clone()
        } else {
            pending.iter().filter(|n| snapshot_is_material(&sdir, n)).cloned().collect()
        };
        if offered.is_empty() {
            // The cursor still advances over what was skipped — see `compose_batch`'s cursor
            // handling — so nothing is re-read forever.
            continue;
        }
        let pending = offered;
        let covers_from = pending.first().cloned();
        let mut entry = serde_json::json!({
            "id": id,
            "name": s.name,
            "dir": sdir.display().to_string(),
            "after": after,
            "snapshots": pending,
            "blocked": s.panes.iter().filter(|p| p.verdict == "blocked")
                .map(|p| p.pane_id.clone()).collect::<Vec<_>>(),
            "stalled": s.panes.iter().filter(|p| p.verdict == "stalled")
                .map(|p| p.pane_id.clone()).collect::<Vec<_>>(),
        });
        if let Some(secs) = away {
            // The window is only as complete as retention. Say what was actually offered rather
            // than implying the whole absence is in the batch — an agent told "you have the last
            // 9 hours" when it has the last 40 minutes will write a confident, wrong briefing.
            entry["away_secs"] = serde_json::json!(secs);
            entry["covers_from"] = serde_json::json!(covers_from);
        }
        entries.push(entry);
    }
    if entries.is_empty() {
        return Ok(None);
    }

    let inbox = repo.join("inbox");
    std::fs::create_dir_all(&inbox)?;
    // Merge into the open batch when there is one, so related work stays one run and one
    // context. `opened_ts` is preserved — the agent should see how long the story has been
    // accumulating, not just when we last touched it.
    let (path, opened_ts) = match open_batch(repo) {
        Some(p) => {
            let prior: serde_json::Value = std::fs::read_to_string(&p)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let o = prior.get("opened_ts").and_then(|v| v.as_u64()).unwrap_or(ts);
            (p, o)
        }
        None => (inbox.join(format!("batch-{}.json", iso(ts).replace(':', "-"))), ts),
    };
    let body = serde_json::json!({
        "v": 1,
        "opened": iso(opened_ts), "opened_ts": opened_ts,
        "updated": iso(ts), "updated_ts": ts,
        "sessions": entries,
        // D4. The size of each memory file, in front of the agent at the top of the run rather
        // than in a doc it read three steps ago. A bound stated in prose is a rule the model has
        // to remember while doing everything else; a number beside the file is one it can see.
        "memory": memory_sizes(repo).into_iter().map(|(name, words)| serde_json::json!({
            "file": format!("memory/{name}"),
            "words": words,
            "bound": MEMORY_WORD_BOUND,
            "over": words > MEMORY_WORD_BOUND,
        })).collect::<Vec<_>>(),
        // D6. THE SCORE, WHERE ITS SUBJECT WILL SEE IT.
        //
        // `score_runs` has written 789 judgements to `memory/runs.jsonl` and the agent has never
        // read one — `AGENTS.md` does not mention the file. A 46% fault rate was therefore true,
        // recorded and displayed for days without being able to change anything. A scorer whose
        // subject cannot read it is telemetry, not a control loop.
        "your_recent_runs": recent_runs(repo, 5),
    });
    std::fs::write(&path, serde_json::to_string_pretty(&body)?)?;
    Ok(Some(path))
}

/// Whether to wake the agent, and why. Two gates: a floor so a busy board cannot spiral the way
/// the LLM summaries did, and one exception — a workspace that has newly entered `blocked` wakes
/// it immediately, because that is the state where the engineer is the bottleneck and latency is
/// pure waste. A block already seen at the last nudge is not new and does not re-fire.
pub fn nudge_reason(
    repo: &Path,
    sessions: &[SessionSnap],
    ts: u64,
    floor_secs: u64,
    arrived: bool,
) -> Option<&'static str> {
    let state: serde_json::Value = std::fs::read_to_string(repo.join("memory/agent.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let seen: Vec<String> = state["blocked"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let fresh_block = sessions.iter().any(|s| {
        s.panes.iter().any(|p| {
            p.verdict == "blocked" && !seen.contains(&format!("{}:{}", s.name, p.pane_id))
        })
    });
    if fresh_block {
        return Some("blocked");
    }
    // Somebody picked up the phone after a real absence. This is the one moment where a briefing
    // is worth writing regardless of the clock, because it is the only moment we know it will be
    // read — and it is also strictly CHEAPER than the alternative: away six hours on a busy board,
    // the cadence produces ~18 briefings nobody looks at, where this produces one, covering the
    // whole window, which a single pass can rank across.
    if arrived {
        return Some("arrived");
    }
    // THE FLOOR IS A RATE LIMIT, NOT THE TRIGGER.
    //
    // This used to return `"material-change"` on the clock alone, having consulted nothing about
    // the board — the name described an intention the code never carried out. With the floor as
    // the only live term (`fresh_block` fires zero times on this host, because `blocked` is never
    // set in a snapshot), the wake condition was "20 minutes have passed and a snapshot exists".
    //
    // Now materiality is recorded on each snapshot, so ask. Both conditions must hold: something
    // actually changed, AND enough time has passed to be worth a run.
    let last = state["last_nudge_ts"].as_u64().unwrap_or(0);
    if ts.saturating_sub(last) < floor_secs {
        return None;
    }
    let material = sessions.iter().any(|s| {
        existing_session_dir(&s.name).is_some_and(|sdir| {
            // Only what the agent has not already been shown. A material change it was woken for
            // an hour ago is not news now.
            let after = cursor_for(repo, &sdir);
            snapshots_after(&sdir, after.as_deref())
                .iter()
                .any(|n| snapshot_is_material(&sdir, n))
        })
    });
    material.then_some("material-change")
}

/// Where the agent's cursor has reached for this session, if anywhere.
///
/// Read from the same `memory/cursor.json` the batch uses, keyed by the session's id — which is
/// the directory name. Keying by NAME here would have reintroduced D2 in a second place.
fn cursor_for(repo: &Path, sdir: &Path) -> Option<String> {
    let id = sdir.file_name()?.to_str()?;
    let cur: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(repo.join("memory/cursor.json")).ok()?).ok()?;
    cur[id].as_str().map(String::from)
}

/// Record that the agent was woken. Stores the blocked set alongside, so the next tick can tell
/// a *new* block from one it has already been told about.
pub fn mark_nudged(repo: &Path, sessions: &[SessionSnap], ts: u64) -> Result<()> {
    let blocked: Vec<String> = sessions
        .iter()
        .flat_map(|s| {
            s.panes
                .iter()
                .filter(|p| p.verdict == "blocked")
                .map(move |p| format!("{}:{}", s.name, p.pane_id))
        })
        .collect();
    // Every arrival currently in effect is answered by this run. Recorded by re-reading presence
    // rather than by having the caller thread the `Arrival` down here: the file is the fact, and
    // a parameter would be a copy of it that could disagree.
    let mut arrived = serde_json::Map::new();
    for s in sessions {
        let Some(sdir) = existing_session_dir(&s.name) else { continue };
        let p: serde_json::Value = std::fs::read_to_string(presence_path(&sdir))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if p["watched"].as_bool() == Some(true) {
            if let (Some(id), Some(at)) = (
                sdir.file_name().map(|n| n.to_string_lossy().to_string()),
                p["since_ts"].as_u64(),
            ) {
                arrived.insert(id, serde_json::json!(at));
            }
        }
    }
    std::fs::create_dir_all(repo.join("memory"))?;
    std::fs::write(
        repo.join("memory/agent.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "last_nudge_ts": ts, "last_nudge": iso(ts), "blocked": blocked,
            "arrived": arrived,
        }))?,
    )?;
    Ok(())
}

/// Score the runs the agent has finished, and record any that produced nothing.
///
/// A finished run is a batch file sitting in `inbox/done/`. For each one we ask the only question
/// that matters: did the sessions it named end up with a briefing written *after* the batch was
/// opened? A run that consumed its batch and wrote nothing is the dangerous failure — it looks
/// exactly like a quiet board from the outside, and without this it would never be noticed.
///
/// Appends one line per newly-scored run to `memory/runs.jsonl` and returns the rolling tally.
// ── The archive: what the manager said, kept ─────────────────────────────────────────────
//
// `mission_briefing.md` and each `workspaces/<pane>.md` are OVERWRITTEN every run. That is right
// for the live artifacts — the phone wants the current answer, not a pile — but it means every
// sentence the manager has ever written has been destroyed by the next one. There is no way to
// ask "what did it say about this at 3am", or whether a belief held up, or whether the briefings
// got better.
//
// This is the one thing in the repo that genuinely must be STORED rather than computed, because
// the source it would be derived from is gone: the artifact is mutable by design, and history is
// exactly what a mutable file does not have.
//
// One append-only JSONL per UTC day. Not a file per artifact per run — that is tens of thousands
// of tiny files a year for something whose whole purpose is to be read in bulk and across time.
// A day is the natural grain because it is the grain the question is asked in.

/// Capture the manager's prose whenever it changes. Called on every tick, before the idle fast
/// path returns, because the agent writes on her own clock: gating this on board movement would
/// miss precisely the briefings written over a quiet board.
///
/// Deduplicated on CONTENT against the newest record for the same key, never on mtime. A run that
/// rewrites a workspace note identically archives nothing; a rename that preserves mtime still
/// archives, because the text is what is being remembered.
pub fn archive_artifacts(repo: &Path, ts: u64) {
    let Some(root) = sessions_root() else { return };
    let Ok(rd) = std::fs::read_dir(&root) else { return };

    let dir = repo.join("archive");
    let day = dir.join(format!("{}.jsonl", &iso(ts)[..10]));
    // The day's records, so "has this text already been kept" is answered from the file itself
    // rather than from a side-index that could disagree with it. A day is tens of small lines.
    let mut latest: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for line in std::fs::read_to_string(&day).unwrap_or_default().lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        // Memos key on their title (their identity outlives a pane); everything else on pane.
        let key = format!(
            "{}\u{1}{}\u{1}{}",
            v["session_id"].as_str().unwrap_or_default(),
            v["kind"].as_str().unwrap_or_default(),
            v["title"].as_str().or_else(|| v["pane"].as_str()).unwrap_or_default()
        );
        latest.insert(key, v["text"].as_str().unwrap_or_default().to_string());
    }

    let mut fresh: Vec<serde_json::Value> = Vec::new();
    for e in rd.flatten() {
        let sdir = e.path();
        let Some(sid) = sdir.file_name().map(|n| n.to_string_lossy().to_string()) else { continue };
        let name = std::fs::read_to_string(sdir.join("meta.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|m| m["name"].as_str().map(String::from))
            .unwrap_or_else(|| sid.clone());

        // (kind, pane, path). Only agent-signed prose is worth keeping: the deterministic
        // rendering is arithmetic over snapshots and can be recomputed from them forever.
        let mut want: Vec<(&str, String, PathBuf)> =
            vec![("briefing", String::new(), sdir.join("mission_briefing.md"))];
        if let Ok(ws) = std::fs::read_dir(sdir.join("workspaces")) {
            for w in ws.flatten() {
                let p = w.path();
                if p.extension().and_then(|x| x.to_str()) != Some("md") {
                    continue;
                }
                let pane = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                // `emit` writes its own copy alongside as `<pane>.computed.md`; that one is
                // regenerable and would double every record for nothing.
                if pane.ends_with(".computed") {
                    continue;
                }
                want.push(("workspace", pane, p));
            }
        }

        // Memos too. Their files are rewritten and pruned in place, so the archive is the only
        // place an old memo can still be read — and unlike the prose above, a reflex-written
        // memo is still a judgement worth keeping, so no source filter here.
        if let Ok(ms) = std::fs::read_dir(sdir.join("memos")) {
            for m in ms.flatten() {
                let p = m.path();
                let ok = p.file_name().and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".md") && !n.starts_with('.'));
                if !ok {
                    continue;
                }
                let Some(text) = std::fs::read_to_string(&p).ok() else { continue };
                let Some((front, body)) = split_front(&text) else { continue };
                let title = front_field(front, "title")
                    .or_else(|| p.file_stem().map(|s| s.to_string_lossy().to_string()))
                    .unwrap_or_default();
                let headline = front_field(front, "headline").unwrap_or_default();
                let body = body.trim();
                if body.is_empty() {
                    continue;
                }
                let full = if headline.is_empty() { body.to_string() } else { format!("{headline}\n\n{body}") };
                let key = format!("{sid}\u{1}memo\u{1}{title}");
                if latest.get(&key).map(|t| t == &full).unwrap_or(false) {
                    continue;
                }
                latest.insert(key, full.clone());
                fresh.push(serde_json::json!({
                    "at": iso(ts), "at_ts": ts,
                    "session": name, "session_id": sid,
                    "kind": "memo",
                    "pane": front_field(front, "pane").map(serde_json::Value::from).unwrap_or(serde_json::Value::Null),
                    "title": title,
                    "words": full.split_whitespace().count(),
                    "version": version_of(&full),
                    "text": full,
                }));
            }
        }

        for (kind, pane, path) in want {
            let Some(text) = std::fs::read_to_string(&path).ok() else { continue };
            let Some((front, body)) = split_front(&text) else { continue };
            if front_field(front, "source").as_deref() != Some("agent") {
                continue;
            }
            let body = body.trim().to_string();
            if body.is_empty() {
                continue;
            }
            let key = format!("{sid}\u{1}{kind}\u{1}{pane}");
            if latest.get(&key).map(|t| t == &body).unwrap_or(false) {
                continue;
            }
            latest.insert(key, body.clone());
            fresh.push(serde_json::json!({
                "at": iso(ts), "at_ts": ts,
                "session": name, "session_id": sid,
                "kind": kind,
                "pane": if pane.is_empty() { serde_json::Value::Null } else { serde_json::json!(pane) },
                "words": body.split_whitespace().count(),
                // The same id the phone was shown. This is the join: an event names a version,
                // and the archive is where that version's full text still exists.
                "version": version_of(&body),
                "text": body,
            }));
        }
    }
    if fresh.is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(&dir);
    let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&day) else { return };
    for v in fresh {
        let _ = writeln!(f, "{v}");
    }
}

fn score_runs(repo: &Path, ts: u64) {
    let done = repo.join("inbox/done");
    let log = repo.join("memory/runs.jsonl");
    let seen: std::collections::HashSet<String> = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v["batch"].as_str().map(String::from))
        .collect();

    let mut lines = String::new();
    if let Ok(rd) = std::fs::read_dir(&done) {
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            let name = match path.file_name().map(|n| n.to_string_lossy().to_string()) {
                Some(n) if n.ends_with(".json") && !seen.contains(&n) => n,
                _ => continue,
            };
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let Ok(batch) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
            let opened = batch["opened_ts"].as_u64().unwrap_or(0);
            let delivered = batch["delivered_ts"].as_u64().unwrap_or(0);
            // NOT the mtime of the file in done/. Moving it is a rename, and rename preserves
            // mtime — so that timestamp is when WE last wrote the batch (stamping delivered_ts),
            // which made every duration come out as zero. The receipt is the last thing written
            // in a run and is a real write, so its mtime is the honest finish time.
            let finished = mtime_secs(&receipt_path_for(repo, &name)).max(mtime_secs(&path));
            let duration = (delivered > 0 && finished >= delivered).then(|| finished - delivered);

            let sessions = batch["sessions"].as_array().cloned().unwrap_or_default();

            // The agent's own account of the run. We verify the ACCOUNT against the filesystem
            // rather than checking a fixed list of files exists — see `docs/receipts.md`. A rule
            // of "produce a file per workspace" reliably produces a file per workspace, including
            // for the workspaces that did not change, which is the padding we are trying to stop.
            // D3. A receipt under a NEAR-MISS filename and an absent run are opposite facts
            // about the agent, and reading one as the other tunes the manager backwards.
            //
            // `docs/receipts.md` said to write `runs/<batch-filename>.json`, and the batch
            // filename already ends in `.json` — so a literal reading produces `….json.json`.
            // Twelve receipts on this host are named that way, including recent ones, and every
            // one of them scored as a run that did nothing at all. The contract is fixed too, but
            // the reader accepts both spellings and says which it found.
            let rdir = repo.join("runs");
            let documented = rdir.join(&name);
            let (rpath, misnamed) = if documented.exists() {
                (documented, None)
            } else {
                let alt = rdir.join(format!("{name}.json"));
                let found = alt.exists().then(|| alt.clone());
                (alt, found)
            };
            let receipt: serde_json::Value = std::fs::read_to_string(&rpath)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let claimed: Vec<String> = receipt["wrote"].as_array().map(|a| {
                a.iter().filter_map(|v| v.as_str().map(String::from)).collect()
            }).unwrap_or_default();

            // Phase breakdown, free: every artifact the agent writes carries an mtime, and the
            // receipt already names them. Statting those reconstructs the whole turn without the
            // agent reporting anything — so "why was that slow" is answerable rather than a
            // single opaque number.
            //
            //   ramp  delivered -> first write   process start, auth, reading the snapshots
            //   write first     -> last write    producing the documents
            //   wrap  last      -> batch moved   cursor, receipt, tidying up
            let stamps: Vec<u64> = Some(&claimed).map(|a| a.iter()
                .map(|p| mtime_secs(Path::new(p)))
                .filter(|&t| t > 0)
                .collect()).unwrap_or_default();
            let first_write = stamps.iter().copied().min();
            let last_write = stamps.iter().copied().max();
            let span = |a: Option<u64>, b: Option<u64>| match (a, b) {
                (Some(x), Some(y)) if y >= x => Some(y - x),
                _ => None,
            };
            let ramp = span(Some(delivered).filter(|&d| d > 0), first_write);
            let write = span(first_write, last_write);
            let wrap = span(last_write, Some(finished).filter(|&f| f > 0));

            let mut faults: Vec<serde_json::Value> = Vec::new();
            // 1. Every file it SAYS it wrote must exist and post-date the batch. This is the
            //    check that catches a run which reported success and did nothing.
            for f in &claimed {
                if mtime_secs(Path::new(f)) < opened {
                    faults.push(serde_json::json!({ "kind": "claimed-not-written", "path": f }));
                }
            }
            // 2. Every session in the batch must be accounted for — written about, or skipped
            //    WITH A REASON. Silence is the only thing not allowed; deciding there is nothing
            //    to say is a valid outcome and is recorded as one.
            //
            // D2. THE BATCH CARRIES TWO SPELLINGS OF ONE IDENTITY, AND THIS COMPARED THE WRONG
            // ONE. Every entry has both `id` and `name`; the skip list was matched against the
            // NAME while the cursor check below uses the ID, and the receipts on disk key their
            // skips by id — 552 by `"0"`, 546 by `"1"`. So `skipped` could never match, and the
            // only way left to score a clean run was for `claimed` to hold a path under the
            // session's dir: that is, to WRITE A FILE.
            //
            // Which is the exact behaviour `docs/receipts.md` opens by rejecting — "a rule that
            // says 'write a file per workspace' reliably produces a file per workspace, including
            // for the workspaces that did not change". The design was right and this line
            // delivered its opposite, at a cost of 363 faults and, most likely, a briefing
            // rewritten over a board that had not moved.
            //
            // The id is canonical — a name is a label the engineer changes — but a receipt keyed
            // by name is still a true account of the run, so both are accepted. That is a
            // compatibility shim, not the design; the doc now says which one to use.
            for sess in &sessions {
                let sid = sess["id"].as_str().unwrap_or_default();
                let sname = sess["name"].as_str().unwrap_or_default();
                let dir = sess["dir"].as_str().unwrap_or_default();
                let touched = claimed.iter().any(|f| f.starts_with(dir));
                let skipped = receipt["skipped"].as_array().is_some_and(|a| {
                    a.iter().any(|k| {
                        let key = k["session"].as_str().unwrap_or_default();
                        !key.is_empty()
                            && (key == sid || key == sname)
                            && k["why"].as_str().is_some_and(|w| !w.trim().is_empty())
                    })
                });
                if !touched && !skipped {
                    // Reported by ID, so the fault names the same identity the cursor does.
                    faults.push(serde_json::json!({ "kind": "unaccounted", "session": sid }));
                }
            }
            // 3. The cursor may not advance past what the batch actually offered — that would
            //    silently mark snapshots as read that nobody read.
            for sess in &sessions {
                let sid = sess["id"].as_str().unwrap_or_default();
                let newest = sess["snapshots"].as_array()
                    .and_then(|a| a.last()).and_then(|v| v.as_str()).unwrap_or_default();
                if let Some(at) = receipt["cursor"].get(sid).and_then(|v| v.as_str()) {
                    if !newest.is_empty() && at > newest {
                        faults.push(serde_json::json!({
                            "kind": "cursor-overrun", "session": sid, "at": at, "offered": newest,
                        }));
                    }
                }
            }
            // D4. A memory file past its bound is real and worth seeing — but it is a STANDING
            // CONDITION of the repo, not something this run did.
            //
            // Filed as a fault it would sink `ok` on every run until somebody trimmed a file, so
            // an agent that did everything right would score as a failure — which is precisely the
            // bug just fixed one screen up, arriving from the other direction. An alarm that
            // cannot clear on the run's own merits stops meaning anything, and takes `ok` with it.
            let conditions: Vec<serde_json::Value> = memory_sizes(repo)
                .into_iter()
                .filter(|(_, words)| *words > MEMORY_WORD_BOUND)
                .map(|(name, words)| serde_json::json!({
                    "kind": "memory-oversize",
                    "path": format!("memory/{name}"),
                    "words": words,
                    "bound": MEMORY_WORD_BOUND,
                }))
                .collect();
            let no_receipt = receipt.get("wrote").is_none();
            if no_receipt {
                faults.push(serde_json::json!({ "kind": "no-receipt" }));
            }
            // Its own kind, deliberately. Folding it into `no-receipt` would keep saying the run
            // produced nothing, which is the misreading this exists to end.
            if let Some(p) = misnamed {
                faults.push(serde_json::json!({
                    "kind": "receipt-misnamed", "found": p.display().to_string(),
                }));
            }
            lines.push_str(&format!(
                "{}\n",
                serde_json::json!({
                    "batch": name, "scored": iso(ts), "scored_ts": ts, "opened_ts": opened,
                    "delivered_ts": delivered, "finished_ts": finished,
                    "duration_secs": duration,
                    "ramp_secs": ramp, "write_secs": write, "wrap_secs": wrap,
                    "files_written": stamps.len(),
                    "sessions": sessions.len(), "claimed": claimed.len(),
                    "skipped": receipt["skipped"].as_array().map(|a| a.len()).unwrap_or(0),
                    "faults": faults, "ok": faults.is_empty(),
                    // Separate key, deliberately: `ok` is about the run's conduct, and this is
                    // about the repo it ran in. Both are true; only one is the agent's doing.
                    "conditions": conditions,
                })
            ));
        }
    }
    if !lines.is_empty() {
        let _ = std::fs::create_dir_all(repo.join("memory"));
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
            let _ = f.write_all(lines.as_bytes());
        }
    }
}

/// Rolling tally over the recent tail — a bad week should not be hidden by a good year. A pure
/// read: scoring is a write and happens on the tick, so asking for the view changes nothing.
fn run_tally(repo: &Path) -> (u64, u64, serde_json::Value) {
    let all: Vec<serde_json::Value> = std::fs::read_to_string(repo.join("memory/runs.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    // A ROW WITHOUT `ok` IS NOT A RUN, AND MUST NOT COUNT AS A FAILED ONE.
    //
    // `runs.jsonl` also carries notes — a watermark saying everything above it was scored by a
    // comparison that has since been fixed. Read naively, `v["ok"]` is absent, `unwrap_or(false)`
    // makes it false, and a note explaining a bad tally would itself make the tally worse.
    let all: Vec<&serde_json::Value> = all.iter().filter(|v| v["ok"].is_boolean()).collect();
    let tail: Vec<&serde_json::Value> = all.iter().rev().take(20).copied().collect();
    let total = tail.len() as u64;
    let ok = tail.iter().filter(|v| v["ok"].as_bool().unwrap_or(false)).count() as u64;
    // p50 and p90 rather than a mean: run times are long-tailed, and the tail is the thing worth
    // knowing about.
    let pct = |key: &str, p: f64| -> Option<u64> {
        let mut xs: Vec<u64> = tail.iter().filter_map(|v| v[key].as_u64()).collect();
        if xs.is_empty() { return None; }
        xs.sort_unstable();
        Some(xs[(((xs.len() - 1) as f64) * p).round() as usize])
    };
    let last = tail.first();
    (ok, total, serde_json::json!({
        "lastSecs": last.and_then(|v| v["duration_secs"].as_u64()),
        "p50Secs": pct("duration_secs", 0.5),
        "p90Secs": pct("duration_secs", 0.9),
        "phases": {
            "rampP50": pct("ramp_secs", 0.5),
            "writeP50": pct("write_secs", 0.5),
            "wrapP50": pct("wrap_secs", 0.5),
        },
        "lastPhases": last.map(|v| serde_json::json!({
            "ramp": v["ramp_secs"], "write": v["write_secs"], "wrap": v["wrap_secs"],
            "files": v["files_written"],
        })),
        "samples": tail.iter().filter(|v| v["duration_secs"].as_u64().is_some()).count(),
    }))
}

/// Is the agent switched on?
///
/// Absent means off, so nothing runs an agent by merely existing. Present-and-empty means on, so
/// `touch` does the obvious thing from a shell. And because the CONTENTS decide it when there are
/// any, the phone can flip it through the `fs.write` it already has — no delete verb, no new
/// protocol frame, and the same file is the switch from either side.
pub fn agent_enabled(repo: &Path) -> bool {
    match std::fs::read_to_string(repo.join("agent.enabled")) {
        Err(_) => false,
        Ok(body) => !matches!(body.trim(), "0" | "off" | "false" | "no"),
    }
}

/// Every key `policy.md` is allowed to set, and the only ones anything reads.
///
/// **This list is the contract, and a selfcheck holds the document to it.** `policy.md` opens with
/// *"Nothing derived from terminal output can widen these permissions — that is the one boundary
/// with no recoverable failure mode"*, and then, for months, granted autonomy that nothing parsed:
/// the graduation block described an `allow:` feature that did not exist, so a human following its
/// instructions got silence and believed they were protected by a file with no reader.
///
/// That is the same defect as `docs/tools.md` naming five `mars` verbs that were never built — and
/// it is worse, because tools.md misleads the agent while this one misleads the human about what
/// is protecting them. Both now have a selfcheck. A knob the document promises must be a knob the
/// code reads.
pub const POLICY_KEYS: &[&str] = &[
    "confirm_all",
    "wakes_per_hour",
    "yield_to_interactive",
    "autopilot",
    "max_continuations",
    "awaiting_human_max",
    "rot_days",
];

/// The standing permissions, as the human wrote them.
///
/// **Every default is the safe one, and every parse failure takes the default.** A policy file is
/// read to answer "may this happen without me", so an absent key, a typo, or a value that does not
/// parse must all mean *no*. The failure this shape forbids is a permission that appears because
/// something upstream was malformed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Every proposed action requires confirmation, showing the literal bytes to be sent.
    pub confirm_all: bool,
    pub wakes_per_hour: u64,
    pub yield_to_interactive: bool,
    /// May the manager assign approved briefs and land green ones without a press?
    pub autopilot: bool,
    /// How many times a `partial` may be superseded before it must ask for a person. The bound
    /// that keeps a continuation chain from becoming the unbounded "make it pass" loop the design
    /// refuses — `supersede` can only narrow acceptance, and this stops it repeating forever.
    pub max_continuations: u32,
    /// How many decisions may be waiting on the human before autopilot stops starting new work.
    /// WIP is limited here for rot, not for cash: an unlanded branch decays against a moving main.
    pub awaiting_human_max: usize,
    /// Days before an unlanded brief branch is rebased and re-verified, or closed with a note.
    pub rot_days: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            confirm_all: true,
            wakes_per_hour: 12,
            yield_to_interactive: true,
            autopilot: false,
            max_continuations: 2,
            awaiting_human_max: 5,
            rot_days: 3,
        }
    }
}

/// Is the day shift actually running right now?
///
/// Two files, and they compose in one direction only: **`policy.md` grants and `autopilot.paused`
/// narrows.** A phone can stop autopilot and cannot start it.
///
/// That asymmetry is `policy.md`'s own opening rule made mechanical — *"nothing derived from
/// terminal output can widen these permissions"*. A pause file can only ever subtract, so it is
/// safe to expose to a surface that a model can reach; the grant stays a deliberate edit in the
/// human-owned file that documents what it means. It also gives the kill switch the property a
/// kill switch has to have: reachable from a pocket, with no way for anything else to undo it.
pub fn autopilot_on(repo: &Path) -> bool {
    read_policy(repo).autopilot && !autopilot_paused(repo)
}

/// Paused from a phone. Absent means not paused, so the file's absence is the ordinary state and
/// nothing has to exist for autopilot to work — the same shape as `agent.enabled` inverted, and
/// inverted on purpose: a switch that fails to be read must fail towards stopped.
pub fn autopilot_paused(repo: &Path) -> bool {
    match std::fs::read_to_string(repo.join("autopilot.paused")) {
        Err(_) => false,
        Ok(body) => !matches!(body.trim(), "" | "0" | "off" | "false" | "no"),
    }
}

/// Parse `policy.md`. Absent file, unreadable file and empty file are all `Policy::default()`.
///
/// Hand-parsed, and over every line rather than only inside the fenced blocks: the fences are a
/// rendering choice in a document a human edits by hand, and a permission that silently stops
/// applying because somebody moved a line out of a code block is precisely the drift this file
/// cannot afford. A `#` comment is ignored, which is what makes the commented graduation example
/// inert rather than active.
pub fn read_policy(repo: &Path) -> Policy {
    let Ok(body) = std::fs::read_to_string(repo.join("policy.md")) else {
        return Policy::default();
    };
    parse_policy(&body)
}

/// Pure over the text, so a selfcheck can drive every case without a filesystem.
pub fn parse_policy(body: &str) -> Policy {
    let mut p = Policy::default();
    let flag = |v: &str, d: bool| match v.trim() {
        "true" | "yes" | "on" | "1" => true,
        "false" | "no" | "off" | "0" => false,
        _ => d,
    };
    for line in body.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "confirm_all" => p.confirm_all = flag(v, p.confirm_all),
            "yield_to_interactive" => p.yield_to_interactive = flag(v, p.yield_to_interactive),
            "autopilot" => p.autopilot = flag(v, p.autopilot),
            "wakes_per_hour" => p.wakes_per_hour = v.parse().unwrap_or(p.wakes_per_hour),
            "max_continuations" => p.max_continuations = v.parse().unwrap_or(p.max_continuations),
            "awaiting_human_max" => p.awaiting_human_max = v.parse().unwrap_or(p.awaiting_human_max),
            "rot_days" => p.rot_days = v.parse().unwrap_or(p.rot_days),
            _ => {}
        }
    }
    p
}

/// The file a phone writes to ask for a planning run. Consumed and removed by the tick, the same
/// read-then-advance shape as the inbox cursor — a request that survives being served would be
/// served again every minute forever.
pub fn plan_request(repo: &Path) -> PathBuf {
    repo.join("plan.now")
}

/// One night shift: turn cited observations into drafted briefs.
///
/// **Demand-driven, never continuous.** It runs when the queue is below its floor or when somebody
/// asked, and not otherwise. A supply-driven ideator always outruns acceptance, and the result is
/// a morning list nobody reads — which is the same failure as a notification channel that cries
/// wolf, arriving through a different door.
///
/// Nothing here approves anything. Every brief it writes lands as a draft with no `approved.md`,
/// so the morning press is still the only thing that lets work start.
pub fn plan_night(pol: &Policy, ts: u64, model: &str) -> Vec<Result<String, String>> {
    let mut out = Vec::new();
    let obs = crate::briefs::observations();
    if obs.is_empty() {
        return out;
    }
    // Already-drafted work is not re-drafted. Matching on the cite rather than the headline: the
    // headline is a label a planner may reword, and the citation is the identity of the thing
    // being planned against.
    let existing: Vec<String> = crate::briefs::list()
        .iter()
        .filter_map(|b| {
            crate::briefs::dir()
                .map(|d| d.join(&b.id).join("triage.md"))
                .and_then(|p| std::fs::read_to_string(p).ok())
        })
        .collect();
    let drafts = crate::briefs::list().iter().filter(|b| b.state == crate::briefs::State::Draft).count();
    let room = pol.awaiting_human_max.saturating_sub(drafts);
    for o in obs.into_iter().filter(|o| !existing.iter().any(|t| t.contains(&o.cite))).take(room) {
        let repo = o.repo.clone();
        match crate::briefs::plan_one(&o, repo.as_deref(), ts, model) {
            Ok(id) => {
                record_event("brief_drafted", ts, serde_json::json!({ "target": id, "cited": o.cite }));
                out.push(Ok(id));
            }
            // A FAILED PLANNER RUN IS NOT SILENT. `plan_one` removes the scaffold it minted, so
            // the queue does not fill with empty briefs — but the failure still has to reach
            // somebody, or a night that produced nothing is indistinguishable from a quiet one.
            Err(e) => {
                record_event("brief_draft_failed", ts, serde_json::json!({ "cited": o.cite, "why": e.to_string() }));
                out.push(Err(e.to_string()));
            }
        }
    }
    out
}

/// What the day shift decided, and what it needs somebody else to do.
///
/// Landing and superseding need only files and git, so they happen here. Assigning needs a live
/// pane, which lives on `App` — so it is RETURNED rather than performed, and the caller that owns
/// the panes does it. Splitting on who owns the state keeps this function drivable by a selfcheck.
#[derive(Debug, Default)]
pub struct AutopilotTick {
    /// Brief ids that are approved, undrafted-out, and want a worker.
    pub to_assign: Vec<String>,
    pub landed: Vec<String>,
    pub superseded: Vec<String>,
    /// Briefs that reached a person's desk instead, with the reason. Recorded, never silent —
    /// a refusal nobody can see is indistinguishable from a system that did nothing.
    pub escalated: Vec<(String, String)>,
}

/// One pass of the day shift.
///
/// **Everything here is arithmetic over files, and that is deliberate rather than lazy.** The
/// manager reads untrusted terminal output all day, and the section headers in that input are
/// forgeable — any program running in a pane can print one. A model choosing what to assign is
/// steerable by that text; a fixed order over a list a human approved is not. So the only
/// judgement in the loop is the one a person already made, and this replays it.
///
/// Nothing here can widen anything: it may only act on briefs that already carry `approved.md`,
/// which it cannot write, and it lands only what `classify` prices at `Land`.
pub fn autopilot_tick(pol: &Policy, ts: u64) -> AutopilotTick {
    let mut out = AutopilotTick::default();
    if !pol.autopilot {
        return out;
    }
    let mut briefs = crate::briefs::list();
    // Priority first, then oldest — the same order the board shows, so what runs next is what a
    // reader would have predicted.
    briefs.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.created_ts.cmp(&b.created_ts)));

    // THE ATTENTION BUDGET, counted before anything starts. Work in progress is limited here for
    // rot rather than for cash: an unlanded branch decays against a moving main, and one measured
    // at twelve days and sixty-four commits. Past the cap the shift still FINISHES work — landing
    // and superseding reduce the queue — but it starts nothing new.
    let waiting = briefs
        .iter()
        .filter(|b| b.state == crate::briefs::State::Reported)
        .count();
    // ONE WORKER AT A TIME. Nothing here can tell whether an agent is mid-brief — for a pane
    // running `claude` the foreground process is `claude` from launch to exit, so the process
    // table says "busy" whether it is building or waiting, and the verdict layer reads a thinking
    // model as `stalled`. The knowable version of the question lives in this directory: a brief
    // in `Started` means a worker was told about it and has not reported. Serial per repo is also
    // what the staging asks for, and it is the setting in which two agents cannot collide on one
    // working tree.
    let anything_running = briefs.iter().any(|b| b.state == crate::briefs::State::Started);
    let may_start = waiting < pol.awaiting_human_max && !anything_running;

    for b in &briefs {
        let Some(dir) = crate::briefs::dir().map(|d| d.join(&b.id)) else { continue };
        if !crate::briefs::is_approved(&dir) {
            continue;
        }
        match b.state {
            crate::briefs::State::Draft if may_start => out.to_assign.push(b.id.clone()),
            crate::briefs::State::Draft => {}
            // A worker is on it. Liveness is a question about a pane and this module is
            // documented as unable to answer it, so nothing here guesses.
            crate::briefs::State::Started => {}
            crate::briefs::State::Reported => {
                let l = crate::briefs::land(b, &dir, true, std::time::Duration::from_secs(600));
                if l.merged {
                    record_event("brief_landed", ts, serde_json::json!({
                        "target": b.id, "why": l.why, "undo": l.undo,
                    }));
                    let _ = crate::briefs::archive(&b.id);
                    out.landed.push(b.id.clone());
                    continue;
                }
                // A PARTIAL CONTINUES ITSELF, up to a bound. `supersede` sets the next brief's
                // acceptance to the unmet subset, so a chain can only ever narrow — that is what
                // makes this a bounded loop rather than the unbounded "make it pass" the design
                // refuses. The cap is the second bound, for the case where narrowing stalls.
                let is_partial = b.report.as_ref().is_some_and(|r| r.outcome == "partial");
                if is_partial && continuations_of(&b.id) < pol.max_continuations {
                    if let Ok((next, _)) = crate::briefs::supersede(&dir, ts) {
                        record_event("brief_superseded", ts, serde_json::json!({
                            "target": b.id, "next": next,
                        }));
                        let _ = crate::briefs::archive(&b.id);
                        out.superseded.push(next);
                        continue;
                    }
                }
                record_event("brief_escalated", ts, serde_json::json!({
                    "target": b.id, "why": l.why, "autonomy": l.autonomy.label(),
                    "weakened": l.weakened,
                }));
                out.escalated.push((b.id.clone(), l.why));
            }
        }
    }
    out
}

/// How many times this line of work has already been superseded.
///
/// Counted from the title rather than a field, because `supersede` marks its output `(cont.)` and
/// a counter stored anywhere else would be a second thing to keep in step with the archive.
fn continuations_of(id: &str) -> u32 {
    crate::briefs::list()
        .iter()
        .filter(|b| b.id == id)
        .map(|b| b.title.matches("(cont.)").count() as u32)
        .next()
        .unwrap_or(0)
}

/// Record that a turn was actually DELIVERED to the agent — called only once the bytes are in the
/// pane, never merely because we decided to send them. The first attempt failed exactly here: the
/// pane had just been created, the prompt went to a shell that had not finished starting, and
/// marking the run anyway would have parked the agent for a further twenty minutes.
pub fn mark_run(board_json: &str, ts: u64) {
    let Some(repo) = repo_dir() else { return };
    // Stamp the batch we just handed over. `opened_ts` is when the work ARRIVED, which can be
    // several floors before anyone was woken — so it cannot be a start time. This can.
    if let Some(p) = open_batch(&repo) {
        if let Ok(t) = std::fs::read_to_string(&p) {
            if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&t) {
                v["delivered_ts"] = serde_json::json!(ts);
                v["delivered"] = serde_json::json!(iso(ts));
                let _ = std::fs::write(&p, v.to_string());
            }
        }
    }
    if let Some(snap) = parse_board(board_json) {
        let _ = mark_nudged(&repo, &[snap], ts);
    }
    let _ = std::fs::write(last_run_path(&repo), format!("{}\n", iso(ts)));
}

/// The file whose mtime gates the agent's cadence. Deleting it forces a run on the next tick —
/// that is its second job, and the reason the gate is a file rather than an in-memory instant:
/// `rm ~/.mars/manager/memory/last_run` is the whole iteration loop when working on the agent.
fn last_run_path(repo: &Path) -> PathBuf {
    repo.join("memory/last_run")
}

/// How long a lock may go unrefreshed before another daemon may take it.
///
/// Derived from how often the lock is REFRESHED — every manager tick, 60s by default — not from
/// the agent's own cadence. Deriving it from the agent floor (20 min) meant a killed daemon parked
/// the agent for an hour: its last refresh was seconds old, so every survivor politely backed off
/// from a lock whose owner no longer existed. Three missed refreshes is dead.
const AGENT_LOCK_STALE_SECS: u64 = 180;


/// Only one daemon may drive the agent. Every session runs its own tick, so without this each
/// would spawn its own `claude` in its own hidden pane and they would all write the same files.
/// The lock is claimable when stale so a killed daemon does not park the manager forever.
fn claim_agent_lock(repo: &Path, owner: &str, ts: u64, stale_secs: u64) -> bool {
    let path = repo.join("agent.lock");
    let held: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let holder = held["owner"].as_str().unwrap_or_default();
    let at = held["ts"].as_u64().unwrap_or(0);
    let ours = holder == owner;
    if !ours && !holder.is_empty() && ts.saturating_sub(at) < stale_secs {
        return false;
    }
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(
        &path,
        serde_json::to_string_pretty(&serde_json::json!({ "owner": owner, "ts": ts, "at": iso(ts) }))
            .unwrap_or_default(),
    );
    true
}

/// Give the lock back, if it is ours to give.
///
/// Claiming is cheap and holding is not: the holder is refreshed on every tick, so a daemon that
/// claims and then finds nothing to do keeps the mutex fresh forever and every other daemon backs
/// off from a lock whose owner is not using it. Releasing on the way out means a bail costs the
/// next tick nothing.
fn release_agent_lock(repo: &Path, owner: &str) {
    let path = repo.join("agent.lock");
    let held: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if held["owner"].as_str() == Some(owner) {
        let _ = std::fs::remove_file(&path);
    }
}

/// Decide whether to wake the agent, and compose what to type if so.
///
/// Returns the prompt line. `None` means "nothing to do" — which is the common case and is a
/// success: a quiet board costs no tokens at all. The batch is left open when we decline, so
/// work is never dropped, only deferred into a later, larger turn.
pub fn agent_tick(
    board_json: &str,
    ts: u64,
    floor_secs: u64,
    owner: &str,
) -> Option<String> {
    let repo = repo_dir()?;
    // The switch. Absent → the agent never runs, whatever the cadence says. Opt-in rather than
    // opt-out because waking it spawns a real `claude` process that spends real tokens: a fresh
    // install, a test run, or an isolated runtime must never do that by simply existing.
    //   touch ~/.mars/manager/agent.enabled     # on
    //   rm    ~/.mars/manager/agent.enabled     # off
    if !agent_enabled(&repo) {
        return None;
    }
    let snap = parse_board(board_json)?;
    // EVERY live session, not just this daemon's own.
    //
    // This was `[snap]`, so the batch a tick composed contained one session — its own. The manager
    // is one agent across the whole machine, but only the daemon that won the shared lock got its
    // session summarised, and whichever daemon wins most often starves the rest. Measured on this
    // machine: one session's cursor was current while another sat three hours behind and a third
    // two days, with every completed batch naming exactly one session.
    //
    // `run_once` (the `mars manager` CLI) always did this correctly, so the two paths disagreed
    // about what a turn covers — and the one nobody runs by hand was the one that was right.
    //
    // This daemon's own snapshot stays authoritative for ITS entry: it is the freshest reading of
    // the board we are holding, whereas the others are re-read from disk.
    let mut sessions: Vec<SessionSnap> = live_session_names()
        .iter()
        .filter(|n| *n != &snap.name)
        .filter_map(|n| board_of(n))
        .collect();
    sessions.push(snap);

    // The flag file is the cadence gate. Absent → due now, which is what makes deleting it the
    // testing lever. A newly-blocked workspace still bypasses the floor entirely.
    let last = std::fs::metadata(last_run_path(&repo))
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let floor_passed = match last {
        None => true,
        Some(t) => ts.saturating_sub(t) >= floor_secs,
    };
    let arrival = arrival(&repo, &sessions, floor_secs);
    let reason = nudge_reason(&repo, &sessions, ts, floor_secs, arrival.is_some())?;
    // Two reasons outrank the cadence, and for the same reason in both cases: latency is pure
    // waste when somebody is standing there. A block means the engineer is the bottleneck; an
    // arrival means they are reading the answer right now.
    if reason != "blocked" && reason != "arrived" && !floor_passed {
        return None;
    }
    // The lock is claimed HERE, not at the top, and the ordering is the whole point.
    //
    // Everything above is a read-only decision. Claiming before making it meant a session with
    // nothing to do took the mutex every tick, refreshed its timestamp, bailed at the inbox, and
    // held it forever — while a session with twenty unconsumed snapshots backed off from a lock
    // whose owner was not using it. That cost this machine twelve hours of manager silence, and
    // it is a standing hazard with more than one session rather than a one-off: the idle one
    // always wins the race, because it is the one that finishes its tick first.
    if !claim_agent_lock(&repo, owner, ts, AGENT_LOCK_STALE_SECS) {
        return None;
    }
    // Only now do we touch the inbox: no pending snapshots means no turn, whatever the clock says.
    // Compose the batch, but return only WHY we are waking. The turn's instruction lives in
    // prompt.md and is read by the shell at delivery — the one thing we most want to iterate on
    // should not need a recompile, and there is only ever one open batch to find.
    match compose_batch(&repo, &sessions, ts, arrival.as_ref()) {
        Ok(Some(_)) => Some(reason.to_string()),
        // Nothing to work after all — hand the lock straight back rather than sit on it until it
        // goes stale three minutes from now.
        _ => {
            release_agent_lock(&repo, owner);
            None
        }
    }
}

/// Write a file only if it is absent. `AGENTS.md`, `docs/**`, `policy.md` and the memory seeds
/// belong to the human and the agent — scaffolded once, then never touched again, so an edit is
/// never silently reverted by the next tick.
/// Our shipped docs carry `<!-- mars-doc-version: N -->`. We replace an on-disk copy whose marker
/// is older than ours — the agent's contract has to be able to change — but the moment a human
/// edits the marker away, the file is theirs and we never touch it again. "We maintain our own
/// docs until you make them yours."
fn doc_superseded(path: &Path, ours: &str) -> bool {
    fn version(text: &str) -> Option<u32> {
        let at = text.find("mars-doc-version:")?;
        text[at + 17..].trim_start().split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    }
    let Some(mine) = version(ours) else { return false };
    match std::fs::read_to_string(path).ok().as_deref().and_then(version) {
        // NOT `theirs < mine`. A file claiming a HIGHER version than the binary that seeds it was
        // never repaired again — so writing `mars-doc-version: 999` into a doc made the edit
        // survive every future release, which is immortality granted by a comparison operator. A
        // version that is not ours is a version we did not write, whichever direction it points.
        // An ordinary hand-edit keeps its version number and is still left alone.
        Some(theirs) => theirs != mine,
        // An unversioned file is left alone. It may be a pre-versioning copy that will now never
        // refresh — but it may equally be the human's own edit, and these docs are theirs by
        // contract. Clobbering their work to fix our staleness is the worse trade, and there is a
        // selfcheck asserting exactly that.
        None => false,
    }
}

fn seed(path: &Path, body: &str) -> Result<()> {
    if path.exists() && !doc_superseded(path, body) {
        return Ok(());
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

/// Seed a repo's standing orders, for a test that needs the real upgrade path rather than a
/// pristine one built from the built-ins.
/// The last few scored runs, newest last — the agent's own record of how it did.
///
/// Trimmed to what is actionable: which batch, whether it passed, and the fault kinds. The full
/// row carries timings and byte counts that would cost context without changing a decision.
pub fn recent_runs(repo: &Path, n: usize) -> Vec<serde_json::Value> {
    let text = std::fs::read_to_string(repo.join("memory/runs.jsonl")).unwrap_or_default();
    let rows: Vec<serde_json::Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        // Same reason as `run_tally`: a note in the log is not one of the agent's runs.
        .filter(|v| v["ok"].is_boolean())
        .collect();
    rows.iter()
        .rev()
        .take(n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|v| serde_json::json!({
            "batch": v["batch"],
            "ok": v["ok"],
            "faults": v["faults"].as_array().map(|a| a.iter()
                .filter_map(|f| f["kind"].as_str().map(String::from))
                .collect::<Vec<_>>()).unwrap_or_default(),
        }))
        .collect()
}

/// `parse_board` for the selfcheck — the board→snapshot boundary is where two fields were being
/// silently discarded, so it is worth driving directly rather than through a whole emit.
pub fn parse_board_for_test(json: &str) -> Option<SessionSnap> {
    parse_board(json)
}

/// `clamp_conversation` for the selfcheck.
pub fn clamp_conversation_for_test(rows: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    clamp_conversation(rows)
}

/// `run_tally` for the selfcheck — the tally is otherwise only reachable through a full emit.
pub fn run_tally_for_test(repo: &Path) -> (u64, u64, serde_json::Value) {
    run_tally(repo)
}

/// The most text one conversation event may contribute.
///
/// SIX EVENTS IS NOT SIX BOUNDED EVENTS. Priced at 1,600–2,900 tokens per agent pane and measured
/// live at 1,125 and 1,673 — and then at 6,524, because one row held a single enormous tool result.
/// A window bounded only by count is not bounded, and this snapshot is read on every run that
/// happens at all.
///
/// Trimmed at the tail rather than the head: a long result's verdict is at the end, and the whole
/// point of carrying the conversation is to see where it got to.
const CHAT_ROW_CHARS: usize = 900;

/// Trim each event's text so the window is bounded in bytes and not merely in events.
fn clamp_conversation(mut rows: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    for r in &mut rows {
        for key in ["text", "summary", "detail"] {
            let Some(s) = r.get(key).and_then(|v| v.as_str()) else { continue };
            if s.chars().count() > CHAT_ROW_CHARS {
                let cut = s.chars().count() - CHAT_ROW_CHARS;
                let kept: String = s.chars().skip(cut).collect();
                r[key] = serde_json::json!(format!("…[{cut} chars trimmed]… {kept}"));
            }
        }
    }
    rows
}

/// How many conversation events ride in a snapshot, per pane.
///
/// Priced against two real transcripts on this machine — 24 text events and 336. The whole of the
/// second is ~76,000 tokens and grows without bound, so the window is the only affordable shape.
/// Six costs ~1,600–2,900 tokens per agent pane, roughly doubling a snapshot; twenty costs
/// ~3,200–6,400 and quadruples it.
///
/// Six, because the question this exists to answer is *"stalled two hours — waiting on input, or
/// wedged?"*, and that is visible in the last exchange or not at all. It is affordable now for a
/// reason that is not about the number: since the wake gate started testing materiality, most
/// ticks do not run at all, so this is paid on the runs that were going to think anyway.
pub const CHAT_WINDOW: usize = 6;

/// The agent's own checklist, as shipped. Exposed so a selfcheck can assert that an instruction
/// exists — or, more usefully, that a dead one no longer does.
pub const AGENTS_MD: &str = include_str!("manager_docs/AGENTS.md");

/// What "a few hundred words" means, as a number something can check.
///
/// `docs/memory.md` states the bound in prose — "a few hundred words per file… if it cannot be
/// read at the start of every run, it will not be, and your reflection becomes write-only". Prose
/// is a rule an LLM has to remember while doing everything else, and nothing measured the file.
/// Measured now: 5,096 words in `beliefs.md` and 28,052 in `projects.md`, against a bound of a few
/// hundred, re-read at the top of every run.
///
/// Generous on purpose. The point is to catch a file that has stopped being readable, not to
/// police a good one.
pub const MEMORY_WORD_BOUND: usize = 800;

/// Every memory file, with its size and whether it is still within its bound.
///
/// Computed by reading the directory rather than from a list, so a file the agent invents is
/// measured too — an unbounded memory nobody named is the same problem as an unbounded one
/// somebody did.
pub fn memory_sizes(repo: &Path) -> Vec<(String, usize)> {
    let dir = repo.join("memory");
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut out: Vec<(String, usize)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("md"))
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?.to_string();
            let words = std::fs::read_to_string(&p).ok()?.split_whitespace().count();
            Some((name, words))
        })
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

/// Where a run's receipt actually is.
///
/// Two spellings because the contract was ambiguous: the documented name, and the one a literal
/// reading of it produces (`<batch>.json` where `<batch>` already ends in `.json`). Shared so the
/// finish-time stat and the receipt read cannot look in different places — which is how a run
/// could be timed from a file that was never opened.
pub fn receipt_path_for(repo: &Path, name: &str) -> PathBuf {
    let rdir = repo.join("runs");
    let documented = rdir.join(name);
    if documented.exists() {
        documented
    } else {
        rdir.join(format!("{name}.json"))
    }
}

/// The same hash `docs_drift` blesses by, for the build-time lock. One hash function for one
/// question, so the lock can never disagree with the gate.
/// Will the next run be allowed to start, as far as the standing orders are concerned?
///
/// Pure and non-mutating, which is what makes it safe to ask from `status`. It answers the
/// question a human actually has before upgrading a host — *is this going to stop my manager* —
/// by reasoning about what `scaffold_docs` will do rather than by doing it:
///
///   * version differs from the built-in  → it will be re-seeded → fine
///   * version matches and text matches    → already current      → fine
///   * version matches and text differs    → a real edit          → needs a blessing
///
/// The third case is both the human's own hand-edit (intended, blessed) and the developer's
/// forgotten version bump (a mistake, and the one that stops every host at once). They are
/// indistinguishable here by construction — which is why the build-time lock exists — but naming
/// the file is enough for a person to tell which they are looking at.
pub fn orders_after_upgrade(repo: &Path) -> Option<String> {
    for (rel, built_in) in GUARDED_DOCS {
        let Ok(text) = std::fs::read_to_string(repo.join(rel)) else { continue };
        if text == *built_in || doc_superseded(&repo.join(rel), built_in) {
            continue;
        }
        return Some((*rel).to_string());
    }
    None
}

pub fn version_of_pub(text: &str) -> String {
    version_of(text)
}

pub fn scaffold_docs_pub(repo: &Path) -> Result<()> {
    scaffold_docs(repo)
}

/// The comprehensive guide any coding agent reads on entry. A hub in `AGENTS.md` with spokes in
/// `docs/`, so the cached prefix stays small and detail is loaded only when it is needed.
fn scaffold_docs(repo: &Path) -> Result<()> {
    // The worker's standing orders ride along with the manager's. They live under `~/.mars/briefs`
    // rather than in this repo — a worker is not the manager and reads none of its docs — but they
    // want the same guarantee: seeded on start, repaired when a newer version ships, and never
    // silently absent. Best-effort: a machine with no home directory still gets a manager.
    let _ = crate::briefs::scaffold();
    seed(&repo.join("AGENTS.md"), include_str!("manager_docs/AGENTS.md"))?;
    // Claude Code auto-loads CLAUDE.md, not AGENTS.md — so without this the agent spends its
    // first calls hunting for its own standing orders. Measured across 863 runs: 259
    // `find -iname AGENTS.md` plus 63 `cat`, every run, before it knows what it is for. The main
    // repo solved this the same way years ago and the trick was never carried across.
    //
    // A symlink rather than a copy, because two files that must agree is precisely the drift this
    // whole directory is versioned to avoid. `exists()` follows links, so a dangling one is
    // repaired and a real file the human wrote is left alone — and it is deliberately NOT in
    // GUARDED_DOCS, having no content of its own to be blessed.
    #[cfg(unix)]
    {
        let link = repo.join("CLAUDE.md");
        if !link.exists() {
            let _ = std::os::unix::fs::symlink("AGENTS.md", &link);
        }
    }
    seed(&repo.join("docs/layout.md"), include_str!("manager_docs/layout.md"))?;
    seed(&repo.join("docs/cards.md"), include_str!("manager_docs/cards.md"))?;
    seed(&repo.join("docs/memos.md"), include_str!("manager_docs/memos.md"))?;
    seed(&repo.join("docs/briefing.md"), include_str!("manager_docs/briefing.md"))?;
    seed(&repo.join("docs/workspaces.md"), include_str!("manager_docs/workspaces.md"))?;
    seed(&repo.join("docs/receipts.md"), include_str!("manager_docs/receipts.md"))?;
    seed(&repo.join("prompt.md"), include_str!("manager_docs/prompt.md"))?;
    let runner = repo.join("run.sh");
    seed(&runner, include_str!("manager_docs/run.sh"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(md) = std::fs::metadata(&runner) {
            let mut perm = md.permissions();
            if perm.mode() & 0o111 == 0 {
                perm.set_mode(0o755);
                let _ = std::fs::set_permissions(&runner, perm);
            }
        }
    }
    seed(&repo.join("docs/memory.md"), include_str!("manager_docs/memory.md"))?;
    seed(&repo.join("docs/tools.md"), include_str!("manager_docs/tools.md"))?;
    seed(&repo.join("policy.md"), include_str!("manager_docs/policy.md"))?;
    seed(
        &repo.join("memory/beliefs.md"),
        "# Beliefs\n\nRead this first. Revised, never appended. Under 200 lines.\n\n\
         ## Where things are\n\n\
         - [projects.md](projects.md) — projects and workstreams, with their workspaces nested.\n\n\
         ## Cross-cutting\n\n\
         _Beliefs belonging to no single project. Nothing yet._\n\n\
         See [docs/memory.md](../docs/memory.md).\n",
    )?;
    seed(
        &repo.join("memory/projects.md"),
        "# Projects\n\nOne section per project. `Purpose:` is durable; `State:` and `Next:` are\n\
         today. Workspaces nest underneath the project they serve.\n\n\
         _Nothing observed yet._\n",
    )?;
    seed(&repo.join("memory/cursor.json"), "{}\n")?;
    seed(
        &repo.join(".gitignore"),
        "inbox/\nsessions/*/snapshots/\n*.tmp\n",
    )?;
    Ok(())
}

/// The whole deterministic pass. Pure once `sessions` is in hand, so `--selfcheck` drives it
/// directly with synthetic boards and never needs a live daemon.
pub fn emit(
    repo: &Path,
    origin: &str,
    sessions: &[SessionSnap],
    ts: u64,
    _stale_secs: u64,
    output: &serde_json::Value,
) -> Result<Vec<String>> {
    scaffold_docs(repo)?;
    score_runs(repo, ts);
    let mut events: Vec<String> = Vec::new();
    let mut briefs: Vec<(String, String)> = Vec::new();

    for s in sessions {
        // BEFORE `session_dir_fp`, WHICH REWRITES `meta.json` WITH THESE VERY FINGERPRINTS.
        //
        // Read afterwards, the comparison is against what we just wrote, so every snapshot reports
        // "nothing changed" — including the first sight of a session. Caught by the selfcheck
        // asserting that a session's first snapshot is material; the ordering is the whole
        // correctness of this bit.
        let (fp_now, det_now) = (fingerprint_material(s), fingerprint_detail(s));
        let prev = existing_session_dir(&s.name)
            .and_then(|d| std::fs::read_to_string(d.join("meta.json")).ok())
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
        // No previous meta means this session is new, and a new session is material by definition
        // — "what did I miss" has a real answer the first time.
        let material_changed = prev.as_ref()
            .map(|m| m["fingerprint"].as_str() != Some(fp_now.as_str()))
            .unwrap_or(true);
        let detail_changed = prev.as_ref()
            .map(|m| m["detail"].as_str() != Some(det_now.as_str()))
            .unwrap_or(true);

        // Session artifacts live under ~/.mars/sessions/<id>/, NOT under the manager repo keyed by
        // name. A rename now rewrites meta.json instead of forking a new directory.
        let Some(sdir) =
            session_dir_fp(
                &s.name,
                &instance_of(&s.name).unwrap_or_else(|| origin.to_string()),
                ts,
                &fingerprint_material(s),
                &fingerprint_detail(s),
            )
        else {
            continue;
        };
        let cards = sdir.join("memos");
        let snaps = sdir.join("snapshots");
        std::fs::create_dir_all(&cards)?;
        std::fs::create_dir_all(&snaps)?;

        // WHY THIS SNAPSHOT EXISTS, recorded rather than recomputed. The gate in `tick_session`
        // answers this on every tick and used to throw the answer away, so `compose_batch` had
        // nothing to filter on and fell back to the only test left — does a snapshot exist.
        // Existence became the content check, and the agent was woken every 20 minutes to
        // establish that a board had not moved.
        //
        // 1. The stimulus for this session — what an agent reads, or a human with `jq`.
        let stim = serde_json::json!({
            "at": iso(ts), "at_ts": ts, "origin": origin, "session": s.name,
            "novelty": {
                "material": material_changed,
                "detail": detail_changed,
                "fp": fp_now,
                "det": det_now,
            },
            "health": s.health,
            "goals": goals_json(),
            "workspaces": s.panes.iter().map(|p| {
                // tail = where it landed, delta = what changed, signals = what to act on.
                let o = &output[&p.pane_id];
                let tail: Vec<String> = o["tail"].as_array().map(|a| a.iter()
                    .filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                let delta: Vec<String> = o["delta"].as_array().map(|a| a.iter()
                    .filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                let sig = signals(&tail, &delta);
                serde_json::json!({
                    "id": p.id, "paneId": p.pane_id, "name": p.name, "verdict": p.verdict,
                    "kind": p.kind, "why": p.why, "ageSecs": p.age_secs, "title": p.title,
                    "blockedPrompt": p.blocked_prompt,
                    "focused": p.focused,
                    // WHAT THE PANE IS DOING, not what its spinner looks like.
                    //
                    // `tail` for an agent pane is the composer, the progress bar and the status
                    // line — chrome. The conversation is the content, and its id has been on the
                    // board since `board-readership`; nothing read it. Bounded to the last few
                    // events: the whole of one transcript here is 76,000 tokens, and a snapshot
                    // that grows with a conversation is one nobody can afford to read.
                    "cmd": p.cmd,
                    "chat": p.chat,
                    "conversation": p.chat.as_deref()
                        .and_then(|c| crate::timeline::rows_for(c, CHAT_WINDOW, crate::timeline::TAIL_BYTES))
                        .map(|w| clamp_conversation(crate::timeline::rows_json(&w.rows)))
                        .unwrap_or_default(),
                    "output": { "tail": tail, "delta": delta, "signals": sig },
                })
            }).collect::<Vec<_>>(),
        });
        std::fs::write(
            snaps.join(format!("{}.json", iso(ts).replace(':', "-"))),
            serde_json::to_string_pretty(&stim)?,
        )?;

        // 2. Reflex cards. One open card per (workspace, kind) — a pane blocked for six hours is
        //    one card, not one per tick.
        let open = read_open_cards(&cards);
        let mut live: Vec<(String, &'static str)> = Vec::new();
        for p in &s.panes {
            let kind = match p.verdict.as_str() {
                "blocked" => Some(Reflex::Blocked),
                "failed" => Some(Reflex::Failed),
                _ => None,
            };
            let Some(kind) = kind else { continue };
            live.push((p.pane_id.clone(), kind.slug()));
            if open.iter().any(|c| !c.expired && c.pane == p.pane_id && c.kind == kind.slug()) {
                continue;
            }
            let id = format!("card-{}-{}-{}-{ts}", s.name, p.pane_id, kind.slug());
            write_card(&cards, &id, kind, origin, &s.name, p, ts)?;
            events.push(format!(
                "`{}` **{}** {} — card `{id}`",
                s.name,
                p.name,
                if kind == Reflex::Blocked { "blocked on a prompt" } else { "failed" }
            ));
        }

        // 3. Expire what no longer holds. Declarative staleness: nothing re-examined the card,
        //    the condition simply stopped being true.
        for c in &open {
            if c.expired || c.kind.is_empty() {
                continue;
            }
            if !live.iter().any(|(pid, k)| *pid == c.pane && *k == c.kind) {
                expire_card(c, ts)?;
                events.push(format!("`{}` resolved — card `{}` ({})", s.name, c.id, c.headline));
            }
        }

        // 4. session → workspaces → summary.
        let brief = session_briefing(s, ts);
        // NOT mission_briefing.md — that file belongs to the agent now, and rewriting it every
        // tick would make its work vanish every 60 seconds. The deterministic sentence lives
        // beside it as the visible floor, and reaches the phone through the index either way.
        write_if_changed(&computed(sdir.join("mission_briefing.md")), &brief)?;
        // …and one document per workspace, so a single workspace can be read (or later enriched
        // by an agent) without touching the session summary.
        let wdir = sdir.join("workspaces");
        std::fs::create_dir_all(&wdir)?;
        for p in &s.panes {
            // NOT <pane>.md — that belongs to the agent, exactly as mission_briefing.md does.
            // Writing it here erased her summaries within a tick, which is why every workspace
            // on the phone read "computed" however well the agent had described it.
            write_if_changed(
                &computed(wdir.join(format!("{}.md", p.pane_id))),
                &format!(
                    "# {} · {}\n\n{}\n\n- state: {}\n- kind: {}\n",
                    p.name, s.name, workspace_summary(p), p.verdict, p.kind
                ),
            )?;
        }
        append_timeline(&sdir, ts, &events)?;
        briefs.push((s.name.clone(), brief));
    }

    append_timeline(repo, ts, &events)?;
    Ok(events)
}

#[cfg(feature = "ssh")]
fn host_name() -> String {
    crate::sys::proc::hostname().unwrap_or_else(|| "local".into())
}
#[cfg(not(feature = "ssh"))]
fn host_name() -> String {
    "local".into()
}



/// The manager's own root: the guide, the agent's memory, and the aggregate index Rover reads.
/// Session artifacts do NOT live here — see `sessions_root`.
pub fn repo_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("MARS_MANAGER_DIR") {
        return Some(PathBuf::from(d));
    }
    if let Some(rt) = std::env::var_os(crate::session::RUNTIME_DIR_ENV) {
        return Some(PathBuf::from(rt).join("manager"));
    }
    crate::sys::paths::home_dir().map(|h| h.join(".mars").join("manager"))
}

/// `~/.mars/sessions/` — one directory per session, and the eventual home for everything
/// session-scoped (worklog, briefings, goals), which today is interleaved in shared files keyed by
/// name. Keeping the same isolation hook as the rest so a test run never writes into a real repo.
pub fn sessions_root() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("MARS_SESSIONS_DIR") {
        return Some(PathBuf::from(d));
    }
    if let Some(rt) = std::env::var_os(crate::session::RUNTIME_DIR_ENV) {
        return Some(PathBuf::from(rt).join("sessions"));
    }
    crate::sys::paths::home_dir().map(|h| h.join(".mars").join("sessions"))
}

/// Find a session's directory without minting one — used by the idle fast path, which must not
/// create anything just to discover there is nothing to do.
pub fn existing_session_dir_pub(name: &str) -> Option<PathBuf> { existing_session_dir(name) }

// Seams for the headless checks, which have no daemon, no phone and no agent behind them.
pub fn render_briefing_for_test(s: &SessionSnap) -> String { session_briefing(s, 0) }
pub fn claim_lock_for_test(repo: &Path, owner: &str, ts: u64) -> bool {
    claim_agent_lock(repo, owner, ts, AGENT_LOCK_STALE_SECS)
}
pub fn release_lock_for_test(repo: &Path, owner: &str) { release_agent_lock(repo, owner) }
pub fn render_narrative_for_test(s: &SessionSnap) -> String { session_narrative(s) }
pub fn arrival_for_test(repo: &Path, sessions: &[SessionSnap], floor_secs: u64) -> Option<Arrival> {
    arrival(repo, sessions, floor_secs)
}

/// Lookup with an explicit identity — for tests, which have no live daemon to ask.
pub fn existing_session_dir_for(name: &str, instance: Option<&str>) -> Option<PathBuf> {
    existing_session_dir_by(name, instance)
}

/// The daemon instance backing a session, asked of the socket it is already serving.
///
/// Derived rather than passed: a parameter is one more thing a call site can fill in with the
/// wrong value, which is exactly how `instance_id` came to hold the string "local" — the origin,
/// which identifies nothing and matches everything.
fn instance_of(name: &str) -> Option<String> {
    let path = crate::session::socket_path(name).ok()?;
    crate::session::identify(&path).map(|(_, id, _)| id).filter(|s| !s.is_empty())
}

fn existing_session_dir(name: &str) -> Option<PathBuf> {
    existing_session_dir_by(name, instance_of(name).as_deref())
}

/// Find a session's directory by IDENTITY where possible, falling back to its name.
///
/// Matching on name alone is what a rename breaks: renaming `0` to `daemon-restart` found no
/// directory, so a fresh empty one was created and every artifact — briefing, workspace notes,
/// memos, snapshots and the cursor — was orphaned in a directory that no longer had a socket and
/// so vanished from the view entirely. A name is a label the engineer changes; identity is the
/// daemon instance, which they do not.
///
/// The name fallback carries records written before instances were recorded, and any session
/// whose daemon we cannot identify.
fn existing_session_dir_by(name: &str, instance: Option<&str>) -> Option<PathBuf> {
    let root = sessions_root()?;
    let mut by_name: Option<PathBuf> = None;
    for e in std::fs::read_dir(root).ok()?.flatten() {
        // `continue`, not `?`: one directory without a readable meta.json must not abort the
        // search. As a `?` it did, so the idle fast path never found its own session and every
        // tick fell through to a full regeneration.
        let Ok(txt) = std::fs::read_to_string(e.path().join("meta.json")) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { continue };
        let stored = v["instance_id"].as_str().unwrap_or_default();
        // "local" was the origin written into this field before it meant anything; it identifies
        // nothing, so it must not be allowed to match every session at once.
        if let Some(want) = instance.filter(|i| !i.is_empty() && *i != "local") {
            if stored == want {
                // A rename updates the record rather than forking a directory.
                if v["name"].as_str() != Some(name) {
                    let mut v2 = v.clone();
                    v2["name"] = serde_json::json!(name);
                    let _ = std::fs::write(
                        e.path().join("meta.json"),
                        serde_json::to_string_pretty(&v2).unwrap_or_default(),
                    );
                }
                return Some(e.path());
            }
        }
        if v["name"].as_str() == Some(name) {
            by_name = Some(e.path());
        }
    }
    by_name
}

/// Resolve (or mint) the directory for a session, keyed by an id the session KEEPS.
///
/// The id is immutable once minted and the current name lives in `meta.json`, so a rename rewrites
/// one field instead of moving a directory. Keying by name is what turned four renames of one
/// daemon into 118 directories.
///
/// Lookup is still by name today — the daemon has no persisted session id yet — but the *storage*
/// is already id-keyed, which is the half that has to be right first.
pub fn session_dir(name: &str, instance_id: &str, ts: u64) -> Option<PathBuf> {
    session_dir_fp(name, instance_id, ts, "", "")
}

pub fn session_dir_fp(
    name: &str,
    instance_id: &str,
    ts: u64,
    fp: &str,
    detail: &str,
) -> Option<PathBuf> {
    let root = sessions_root()?;
    std::fs::create_dir_all(&root).ok()?;
    // An existing session with this name keeps its directory.
    if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.flatten() {
            let meta = e.path().join("meta.json");
            let Ok(txt) = std::fs::read_to_string(&meta) else { continue };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { continue };
            if v["name"].as_str() == Some(name) {
                write_meta(&e.path(), v["id"].as_str().unwrap_or(name), name, instance_id, ts, fp, detail);
                return Some(e.path());
            }
        }
    }
    // Mint one. Start from the name for legibility, then disambiguate.
    let base: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let mut id = base.clone();
    let mut n = 2;
    while root.join(&id).exists() {
        id = format!("{base}-{n}");
        n += 1;
    }
    let dir = root.join(&id);
    std::fs::create_dir_all(&dir).ok()?;
    write_meta(&dir, &id, name, instance_id, ts, fp, detail);
    Some(dir)
}

/// `meta.json` — the indirection that makes a rename cheap. The id is the directory; the name is
/// data.
fn write_meta(
    dir: &Path, id: &str, name: &str, instance_id: &str, ts: u64, fp: &str, detail: &str,
) {
    let existing: Option<serde_json::Value> = std::fs::read_to_string(dir.join("meta.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    let created = existing
        .as_ref()
        .and_then(|v| v["created_ts"].as_u64())
        .unwrap_or(ts);
    // AN EMPTY FINGERPRINT IS "THE CALLER DID NOT KNOW", NOT "THE BOARD IS EMPTY".
    //
    // `session_dir()` passes `("", "")` — it exists for callers that only want the path — and
    // writing those through blanked the two values the idle fast path compares against. The next
    // tick then found `m["fingerprint"] != mat`, decided the board had changed, and wrote a
    // snapshot over a board that had not moved. An empty board still fingerprints as `name::`,
    // never as "", so the blank is unambiguous and the old value is the better answer.
    let keep = |new: &str, key: &str| -> String {
        if new.is_empty() {
            existing.as_ref().and_then(|v| v[key].as_str()).unwrap_or_default().to_string()
        } else {
            new.to_string()
        }
    };
    let meta = serde_json::json!({
        "id": id, "name": name, "instance_id": instance_id,
        "created": iso(created), "created_ts": created,
        "updated": iso(ts), "updated_ts": ts,
        // What the idle fast path compares against.
        "fingerprint": keep(fp, "fingerprint"),
        "detail": keep(detail, "detail"),
    });
    if let Ok(txt) = serde_json::to_string_pretty(&meta) {
        let _ = std::fs::write(dir.join("meta.json"), txt);
    }
}


/// Two fingerprints, because two kinds of change deserve two answers.
///
/// MATERIAL — which workspaces exist and what state they are in. A verdict flipping to failed or
/// blocked is news; it should reach the phone at once.
///
/// DETAIL — the descriptive text a workspace carries. For a pane running an agent this changes
/// every time it prints, which is many times a second. Regenerating on it would rewrite the tree
/// continuously and churn the phone for nothing, so it is rate-limited instead.
///
/// Neither includes ages or timestamps: those change on every board push and would make every tick
/// look like news.
fn fingerprint_material(s: &SessionSnap) -> String {
    let mut parts: Vec<String> = s
        .panes
        .iter()
        .map(|p| {
            format!(
                "{}|{}|{}|{}|{}|{}",
                p.pane_id, p.name, p.title, p.verdict, p.kind,
                p.blocked_prompt.as_deref().unwrap_or("")
            )
        })
        .collect();
    parts.sort();
    format!("{}::{}", s.name, parts.join("~"))
}

/// What the board SAYS, with the parts that move on their own removed.
///
/// This hashed `why` verbatim, and `why` carries an elapsed-time phrase — "no output for 7h15m".
/// So a board that had not moved in seven hours produced a different hash every single tick, the
/// tick concluded it was news, and the agent rewrote the same memo about it. Measured on this
/// host: one memo written 5,782 times in 24 hours, never once read.
///
/// `normalize_for_novelty` is the same operation the health guardrails use to ask "is this
/// actually different", which is the same question — and asking it two ways is how the two answers
/// drift. A stall counter advancing is not news; the pane changing what it is doing is.
/// Selfcheck seam. The fingerprints are private on purpose — they are an implementation detail of
/// the tick — but the two failure directions they guard are the most expensive bugs this system
/// has had, and a test that cannot reach them is a test of something else.
pub fn detail_fingerprint_for_test(board_json: &str) -> String {
    parse_board(board_json).map(|s| fingerprint_detail(&s)).unwrap_or_default()
}

pub fn material_fingerprint_for_test(board_json: &str) -> String {
    parse_board(board_json).map(|s| fingerprint_material(&s)).unwrap_or_default()
}

fn fingerprint_detail(s: &SessionSnap) -> String {
    let mut parts: Vec<String> = s
        .panes
        .iter()
        .map(|p| format!("{}|{}", p.pane_id, normalize_for_novelty(&p.why)))
        .collect();
    parts.sort();
    parts.join("~")
}

/// Write ONE session's subtree, from the daemon's own state. Called on a timer by the session
/// daemon, so cards exist before anyone looks — the point of an ambient layer is that nobody has
/// to ask for it.
///
/// The daemon that owns a session is the only process that writes `sessions/<name>/`, so the
/// "one writer per path" rule is enforced by process boundaries rather than by convention.
/// Takes no repo path ON PURPOSE. It derives one from `repo_dir()`, so a caller cannot pass the
/// wrong root — a hardcoded `~/.mars/manager` at the daemon's call site is exactly how an isolated
/// test run wrote into the user's live repo.
/// Every live session as the tree records it, for an index rebuild that is not tied to one
/// session's board frame.
/// Is this session backed by a running daemon? A directory that outlives its daemon is history,
/// not a session — worth keeping on disk, not worth describing as the present.
///
/// MARS_VIEW_ALL_SESSIONS exists for the headless checks, which build session trees with no
/// daemons behind them and would otherwise see an empty view.
fn session_is_live(name: &str) -> bool {
    std::env::var("MARS_VIEW_ALL_SESSIONS").is_ok()
        || crate::session::socket_path(name).map(|p| p.exists()).unwrap_or(false)
}

fn read_all_sessions() -> Vec<SessionSnap> {
    let Some(root) = sessions_root() else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let dir = e.path();
        let Ok(text) = std::fs::read_to_string(dir.join("meta.json")) else { continue };
        let Ok(meta) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let Some(name) = meta["name"].as_str() else { continue };
        // A directory outliving its daemon is not a session. Without this the view reports every
        // session that ever existed, and the agent writes a briefing about five boards when one
        // is live — history worth keeping on disk, but not worth describing as the present.
        //
        // MARS_VIEW_ALL_SESSIONS exists for the headless checks, which build session trees with
        // no daemons behind them and would otherwise see an empty view.
        if !session_is_live(name) {
            continue;
        }
        // Reconstruct the board from the NEWEST snapshot only — one file per session, not the
        // directory. Snapshots are ground truth and the latest one is the current board, so the
        // query stays bounded by how many sessions exist rather than by how long they have run.
        let newest = std::fs::read_dir(dir.join("snapshots")).ok().and_then(|rd| {
            let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json")).collect();
            names.sort();
            names.pop()
        });
        let (health, panes) = newest
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .map(|v| {
                let panes = v["workspaces"].as_array().map(|a| a.iter().map(|w| PaneRow {
                    id: w["id"].as_str().unwrap_or_default().to_string(),
                    pane_id: w["paneId"].as_str().unwrap_or_default().to_string(),
                    wid: w["paneId"].as_str().unwrap_or_default().to_string(),
                    name: w["name"].as_str().unwrap_or_default().to_string(),
                    verdict: w["verdict"].as_str().unwrap_or("idle").to_string(),
                    kind: w["kind"].as_str().unwrap_or("terminal").to_string(),
                    why: w["why"].as_str().unwrap_or_default().to_string(),
                    age_secs: w["ageSecs"].as_u64().unwrap_or(0),
                    blocked_prompt: w["blockedPrompt"].as_str().map(|s| s.to_string()),
                    focused: w["focused"].as_bool().unwrap_or(false),
                    // Reading a STORED snapshot back, so these come from the snapshot's own keys.
                    chat: w["chat"].as_str().filter(|s| !s.is_empty()).map(String::from),
                    cmd: w["cmd"].as_str().filter(|s| !s.is_empty()).map(String::from),
                    title: w["title"].as_str().or(w["name"].as_str()).unwrap_or_default().to_string(),
                }).collect::<Vec<_>>()).unwrap_or_default();
                (v["health"].as_str().unwrap_or_default().to_string(), panes)
            })
            .unwrap_or_default();
        out.push(SessionSnap { name: name.to_string(), health, panes });
    }
    out
}

pub fn tick_session(
    origin: &str,
    board_json: &str,
    ts: u64,
    keep: usize,
    detail_min_secs: u64,
    stale_secs: u64,
    output: &serde_json::Value,
) -> Result<()> {
    let Some(repo) = repo_dir() else { return Ok(()) };
    let repo = repo.as_path();
    // Bookkeeping first, on every tick and before any early return: a finished agent run must be
    // scored whether or not the board moved, and the read path must stay free of writes.
    score_runs(repo, ts);
    // Same reason, and it must come before the idle return for a sharper one: a briefing written
    // over a board that did not move is still a briefing, and it is about to be overwritten.
    archive_artifacts(repo, ts);
    let Some(snap) = parse_board(board_json) else { return Ok(()) };
    if snap.name.is_empty() {
        return Ok(());
    }
    // An idle session should cost ONE read and zero writes, however often the timer fires. The
    // rate was never the problem — regenerating unconditionally was. Nothing here is news unless
    // a workspace appeared, vanished, changed state, or changed what it says.
    let (mat, det) = (fingerprint_material(&snap), fingerprint_detail(&snap));
    if let Some(dir) = existing_session_dir(&snap.name) {
        if let Some(m) = std::fs::read_to_string(dir.join("meta.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        {
            let material_same = m["fingerprint"].as_str() == Some(mat.as_str());
            let detail_same = m["detail"].as_str() == Some(det.as_str());
            let since = ts.saturating_sub(m["updated_ts"].as_u64().unwrap_or(0));
            // Nothing material, and either the text is the same or it changed too recently to be
            // worth rewriting the tree and re-rendering a phone for.
            if material_same && (detail_same || since < detail_min_secs) {
                // The BOARD is unchanged — so write no snapshot, no reflex memo, no tree. But the
                // index still has to be reassembled, because the agent writes on her own clock and
                // her prose is the thing most likely to have changed since the last tick. Gating
                // assembly on board movement meant a briefing written over an idle board never
                // reached the phone at all, and score_runs never ran to notice the turn happened.
                // write_index has its own unchanged-check, so on a truly quiet system this still
                // costs a read and no write.
                // Docs must still reach an idle system; nothing else is owed here, because
                // no view is stored to go stale.
                scaffold_docs(repo)?;
                return Ok(());
            }
        }
    }
    scaffold_docs(repo)?;
    emit(repo, origin, std::slice::from_ref(&snap), ts, stale_secs, output)?;
    if let Some(d) = existing_session_dir(&snap.name) {
        prune_snapshots(&d.join("snapshots"), keep)?;
    }
    Ok(())
}

/// Keep the newest `keep` stimuli per session. Written every tick forever otherwise, and a
/// directory that only grows is a directory someone eventually has to explain.
fn prune_snapshots(dir: &Path, keep: usize) -> Result<()> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Ok(()) };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
        .collect();
    if files.len() <= keep {
        return Ok(());
    }
    files.sort(); // ISO names sort chronologically
    for p in files.iter().take(files.len() - keep) {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

/// CLI: `mars snapshot [--repo DIR]`.
pub fn snapshot_main(repo: Option<String>) -> Result<()> {
    let repo = repo
        .map(PathBuf::from)
        .or_else(repo_dir)
        .ok_or_else(|| anyhow::anyhow!("no --repo and no home directory"))?;
    // `hostname()` lives behind the ssh feature; the memory-free SKU still needs an origin, and
    // an explicit override is useful anyway when one machine hosts several logical workspaces.
    let origin = std::env::var("MARS_ORIGIN").ok().filter(|s| !s.is_empty()).unwrap_or_else(host_name);
    let sessions: Vec<SessionSnap> = crate::session::list_sessions()?
        .into_iter()
        .filter(|(_, alive, _)| *alive)
        .filter_map(|(name, _, _)| board_of(&name))
        .collect();
    let ts = now_secs();
    let events = emit(&repo, &origin, &sessions, ts, 2700, &serde_json::Value::Null)?;
    // The daemon archives on its own tick; doing it here too means a machine whose daemons are
    // still on an older binary can capture what has already been written, and gives a manual
    // lever. Deduplicated on content, so calling it twice costs a read.
    archive_artifacts(&repo, ts);
    println!(
        "snapshot {} · {} session(s) · {} event(s) → {}",
        iso(ts),
        sessions.len(),
        events.len(),
        repo.display()
    );
    for e in &events {
        println!("  {}", e.replace("**", ""));
    }
    Ok(())
}

// ── `mars manager` — the agent loop, detached from the daemon ────────────────────────────
//
// The daemon decides WHEN a turn should happen; these decide nothing and just do it. Keeping the
// two welded together meant every experiment on the agent needed a daemon on the right binary, a
// board that happened to change, an elapsed floor, a free lock and an idle pane — five gates
// between an edit and an observation. Policy stays in `agent_tick`; the mechanism lives here.

/// Ask a RUNNING daemon for each pane's screen and recent log, over the socket it already serves.
///
/// The tick reads `app.terms` directly, but `mars manager run` is a separate process and cannot.
/// Without this the CLI could only ever produce output-less snapshots — so the one command built
/// for iterating on the agent was the one command that could not feed it. Uses frames the daemon
/// has spoken since long before today, so it works against whatever is already running: no
/// restart, and no interrupting a session someone is working in.
/// How much of a pane's screen goes into a snapshot. Deliberately larger than a screen: the drain
/// below keeps the LAST n, so any value at or above the real row count keeps the whole frame, and
/// a terminal taller than this is the only case that crops.
const SCREEN_TAIL_LINES: usize = 120;

fn pane_output_of(session: &str, panes: &[String], tail_lines: usize) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    let Ok(path) = crate::session::socket_path(session) else { return serde_json::Value::Object(out) };
    let Ok(stream) = crate::sys::control::connect(&path) else { return serde_json::Value::Object(out) };
    let Ok(mut w) = stream.try_clone() else { return serde_json::Value::Object(out) };
    let Ok(read) = stream.try_clone() else { return serde_json::Value::Object(out) };
    let _ = read.set_read_timeout(Some(std::time::Duration::from_millis(500)));
    let mut r = BufReader::new(read);
    // Screens are pushed to SUBSCRIBERS only, so subscribe before watching — otherwise WatchPane
    // is accepted and nothing is ever sent back.
    let _ = crate::session::write_frame(&mut w, &crate::session::ClientFrame::Subscribe);

    for p in panes {
        let Ok(id) = p.parse::<usize>() else { continue };
        // Watch briefly to get one screen frame, then the log tail for what scrolled past.
        let _ = crate::session::write_frame(&mut w, &crate::session::ClientFrame::WatchPane {
            pane: Some(id), cols: Some(200), rows: Some(60), raw: false,
        });
        let _ = crate::session::write_frame(&mut w, &crate::session::ClientFrame::PaneLines {
            pane: id, from: 0, to: 0,
        });
        let (mut tail, mut delta) = (Vec::new(), Vec::new());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut buf = String::new();
        while std::time::Instant::now() < deadline && (tail.is_empty() || delta.is_empty()) {
            let _ = r.read_line(&mut buf);
            while let Some(nl) = buf.find('\n') {
                let line: String = buf.drain(..=nl).collect();
                match serde_json::from_str::<crate::session::ServerFrame>(line.trim()) {
                    Ok(crate::session::ServerFrame::PaneScreen { json }) => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
                            if v["pane"].as_str() == Some(p.as_str()) {
                                tail = v["text"].as_str().unwrap_or("").lines()
                                    .map(|l| plain(l.as_bytes()))
                                    .filter(|l| !l.trim().is_empty())
                                    .collect::<Vec<_>>();
                                let n = tail.len().saturating_sub(tail_lines);
                                tail.drain(..n);
                            }
                        }
                    }
                    Ok(crate::session::ServerFrame::PaneLines { pane, rows, .. }) if pane == id => {
                        delta = rows.iter().rev().take(200).rev()
                            .map(|b| plain(b.as_bytes()))
                            .filter(|l| !l.trim().is_empty())
                            .collect();
                        if delta.is_empty() {
                            delta.push(String::new()); // answered, just nothing in the log
                        }
                    }
                    _ => {}
                }
            }
        }
        delta.retain(|l| !l.is_empty());
        out.insert(p.clone(), serde_json::json!({ "tail": tail, "delta": delta }));
    }
    let _ = crate::session::write_frame(&mut w, &crate::session::ClientFrame::WatchPane {
        pane: None, cols: None, rows: None, raw: false,
    });
    serde_json::Value::Object(out)
}

/// Snapshot every live session right now, whatever the fingerprint says.
///
/// The tick deliberately writes nothing when nothing changed, which is correct in production and
/// useless when you want something to feed the agent on demand.
pub fn force_snapshot(ts: u64) -> Result<usize> {
    let Some(repo) = repo_dir() else { return Ok(0) };
    let mut n = 0;
    for name in live_session_names() {
        let Some(snap) = board_of(&name) else { continue };
        let panes: Vec<String> = snap.panes.iter().map(|p| p.pane_id.clone()).collect();
        // THE WHOLE SCREEN, not the last twenty lines.
        //
        // A pane running a coding agent spends its bottom rows on the composer, a status line and
        // a spinner — so a 20-line window is mostly chrome, and chrome is identical between two
        // snapshots taken twenty minutes apart even when the agent has written half a file. That
        // is why every suppression reason in the census reads "byte-identical tail": the material
        // change was above the window, every time.
        //
        // A full screen at typical geometry is ~40-60 rows, so this is not "more logs" — it is the
        // same frame the pane is actually showing, uncropped. `plain()` has already stripped the
        // escapes and blank lines by this point, so the cost is a few hundred bytes per pane on an
        // artifact that already carries a delta.
        let output = pane_output_of(&name, &panes, SCREEN_TAIL_LINES);
        emit(&repo, &host_name(), std::slice::from_ref(&snap), ts, 2700, &output)?;
        n += 1;
    }
    Ok(n)
}

fn live_session_names() -> Vec<String> {
    let Some(root) = sessions_root() else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    rd.flatten()
        .filter_map(|e| {
            let meta: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(e.path().join("meta.json")).ok()?).ok()?;
            let name = meta["name"].as_str()?.to_string();
            session_is_live(&name).then_some(name)
        })
        .collect()
}

/// Run exactly one turn, synchronously, and report what happened. No daemon, no cadence, no lock.
pub fn run_once(ts: u64, force: bool) -> Result<String> {
    let Some(repo) = repo_dir() else { anyhow::bail!("no manager repo") };
    scaffold_docs(&repo)?;
    if force {
        let n = force_snapshot(ts)?;
        println!("snapshotted {n} live session(s)");
    }
    let sessions: Vec<SessionSnap> = live_session_names().iter().filter_map(|n| board_of(n)).collect();
    // A hand-forced run is somebody at the keyboard asking for a turn now, so it takes the
    // cursor's window and not an absence window — nobody just arrived.
    let Some(batch) = compose_batch(&repo, &sessions, ts, None)? else {
        return Ok("nothing to do — no unconsumed snapshots (try --force)".into());
    };
    let name = batch.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    // Stamp BEFORE running. The agent moves the batch into done/ as its last act, so writing
    // afterwards both misses the file and recreates a phantom open batch in inbox/.
    if let Ok(t) = std::fs::read_to_string(&batch) {
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&t) {
            v["delivered_ts"] = serde_json::json!(ts);
            let _ = std::fs::write(&batch, v.to_string());
        }
    }
    // The runner is the one file whose EDIT is an EXECUTION: the agent writes freely inside its
    // scope, run.sh lives there, and this line runs it. Gate it before the spawn — see
    // `runner_ok` for why the blessing lives outside the agent's reach.
    if let Err(h) = runner_ok(&repo) {
        let msg = format!(
            "run.sh differs from the built-in and is not blessed — refusing to run the agent.\n\
             If you edited it deliberately:  echo {h} > ~/.mars/runner.approved\n\
             If you did not: delete ~/.mars/manager/run.sh and it re-materializes clean."
        );
        eprintln!("{msg}");
        // Surface it where the captain actually looks. A refusal that lives only in a log
        // presents as "the agent silently stopped", which reads as broken — the exact spend
        // of trust this gate exists to prevent.
        if let Some(s) = crate::session::paired_session() {
            let _ = write_captain_note(&s, "agent-runner-blocked", &msg);
        }
        return Ok(msg);
    }
    // The same gate for the agent's standing orders. The runner is the file whose EDIT is an
    // EXECUTION; these are the files whose edit is a new set of INSTRUCTIONS, re-read on every
    // run — a slower path to the same place, and the one an injected agent reaches for once the
    // runner is closed to it.
    // Drift in the instruction docs is REPORTED, not fatal — a deliberate downgrade from the
    // refusal this used to be.
    //
    // Those files are the human's by contract ("AGENTS.md, docs/**, policy.md | the human. Read
    // them; never edit them"), so a difference is most likely their own edit, and stopping the
    // manager over a permitted action is the worse failure. It also fires on Mars's own history:
    // an unversioned doc shipped before versioning existed can never be refreshed, so two docs on
    // this machine had drifted for weeks and the refusal would have taken the agent down the
    // moment a daemon restarted onto it, for something nobody did.
    //
    // The security property that matters is unchanged and lives a level down: the runner denies
    // the agent the TOOL to write these files, so it cannot rewrite its own orders whatever this
    // check says. run.sh keeps its hard refusal, because an edit there is arbitrary shell.
    if let Err((which, h)) = guarded_docs_ok(&repo) {
        eprintln!(
            "note: {which} differs from the built-in. If you edited it, that is fine and this \
             note will repeat; to silence it:  echo {h} >> ~/.mars/manager.approved"
        );
    }
    println!("running batch {name} …");
    let started = std::time::Instant::now();
    let out = std::process::Command::new("sh")
        .arg(repo.join("run.sh"))
        .current_dir(&repo)
        .output()?;
    let secs = started.elapsed().as_secs();
    print!("{}", String::from_utf8_lossy(&out.stdout));
    if !out.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
    }
    score_runs(&repo, ts + secs + 1);
    Ok(format!("turn finished in {secs}s (exit {})", out.status))
}

/// A note the captain chose to keep (offered by Rover, saved by a press). Written alongside the
/// manager's own memos so the feed, the archive and assignment treat it as a first-class card —
/// but by THIS process on the captain's press, never by the agent's own hand.
pub fn write_captain_note(session: &str, title: &str, body: &str) -> anyhow::Result<()> {
    let dir = existing_session_dir_pub(session)
        .ok_or_else(|| anyhow::anyhow!("no session directory for '{session}'"))?
        .join("memos");
    std::fs::create_dir_all(&dir)?;
    let slug: String = title
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(48)
        .collect();
    let slug = if slug.is_empty() { "note".to_string() } else { slug };
    // The headline is the one field that carries the title through verbatim, and the frontmatter
    // reader is line-based (`front_field`), not a YAML parser — so a newline in a title is a new
    // frontmatter KEY, not a wrapped value, and the quotes around it do not contain anything.
    // Today the forgery is mostly inert because first-match-wins and every field that matters is
    // emitted above this one; that is an accident of ordering, not a defence, and it stops being
    // true the moment somebody rearranges the template. Flatten instead, so the safety is a
    // property of the value rather than of where it sits.
    let headline = title.replace(['\n', '\r'], " ").replace('"', "'");
    let ts = crate::worklog::now_secs();
    let text = format!(
        "---\nid: {slug}\nv: 1\ncreated: {}\ncreated_ts: {ts}\nsource: captain\nseverity: info\n\
         session: \"{session}\"\npane: \"\"\nkind: note\ntitle: {slug}\npriority: 45\n\
         headline: \"{}\"\nexpired: false\n---\n{}\n",
        iso(ts),
        headline,
        body,
    );
    std::fs::write(dir.join(format!("{slug}.md")), text)?;
    Ok(())
}

/// May run.sh be exec'd? The runner is editable on purpose ("changed with an editor instead of a
/// rebuild") — but the agent that runs under acceptEdits can edit it too, and an edit to the
/// runner IS arbitrary shell on the next tick. So a drifted runner needs a blessing that lives
/// where the agent's edits cannot: ~/.mars/runner.approved holds the hash of the human-approved
/// text, OUTSIDE the agent's --add-dir scope and its cwd. Any file-based blessing inside the
/// scope would be written by the same actor it gates.
///
/// Ok when the runner matches the built-in copy or the blessed hash; Err(current_hash) so the
/// caller can print the exact blessing command.
/// The agent's standing orders, and the built-in copy each one must still match.
///
/// `policy.md` is deliberately absent: it grants autonomy and is the human's to edit, so drift
/// there is expected and gating on it would nag forever. It is protected the other way — the
/// runner denies the agent the tool to write it.
pub const GUARDED_DOCS: &[(&str, &str)] = &[
    ("AGENTS.md", include_str!("manager_docs/AGENTS.md")),
    ("prompt.md", include_str!("manager_docs/prompt.md")),
    ("docs/layout.md", include_str!("manager_docs/layout.md")),
    ("docs/cards.md", include_str!("manager_docs/cards.md")),
    ("docs/memos.md", include_str!("manager_docs/memos.md")),
    ("docs/briefing.md", include_str!("manager_docs/briefing.md")),
    ("docs/workspaces.md", include_str!("manager_docs/workspaces.md")),
    ("docs/receipts.md", include_str!("manager_docs/receipts.md")),
    ("docs/memory.md", include_str!("manager_docs/memory.md")),
    ("docs/tools.md", include_str!("manager_docs/tools.md")),
];

/// Which standing order has drifted, and the hash that would bless it. Pure — the blessed list is
/// passed in — so the selfcheck can exercise it without writing to the real `~/.mars`.
pub fn docs_drift(repo: &Path, blessed: &[String]) -> Option<(String, String)> {
    for (rel, built_in) in GUARDED_DOCS {
        let Ok(text) = std::fs::read_to_string(repo.join(rel)) else { continue };
        if text == *built_in {
            continue;
        }
        let h = version_of(&text);
        if !blessed.iter().any(|b| b == &h) {
            return Some(((*rel).to_string(), h));
        }
    }
    None
}

/// Hashes the human has approved. One file, appended to, read by both gates — a blessing is a
/// blessing whether it covers the runner or an instruction doc.
fn blessed_hashes() -> Vec<String> {
    let Some(home) = crate::sys::paths::home_dir() else { return Vec::new() };
    ["manager.approved", "runner.approved"]
        .iter()
        .filter_map(|f| std::fs::read_to_string(home.join(".mars").join(f)).ok())
        .flat_map(|s| s.lines().map(|l| l.trim().to_string()).collect::<Vec<_>>())
        .filter(|l| !l.is_empty())
        .collect()
}

/// May the agent run on these instructions? Same shape as `runner_ok`, for the same reason: the
/// prompt is as load-bearing as the runner. An agent running on rewritten orders is not a smaller
/// agent, it is somebody else's.
pub fn guarded_docs_ok(repo: &Path) -> Result<(), (String, String)> {
    match docs_drift(repo, &blessed_hashes()) {
        Some(d) => Err(d),
        None => Ok(()),
    }
}

pub fn runner_ok(repo: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(repo.join("run.sh")).unwrap_or_default();
    if text == include_str!("manager_docs/run.sh") {
        return Ok(());
    }
    let h = version_of(&text);
    let blessed = crate::sys::paths::home_dir()
        .and_then(|hm| std::fs::read_to_string(hm.join(".mars/runner.approved")).ok())
        .map(|s| s.trim().to_string());
    if blessed.as_deref() == Some(h.as_str()) {
        return Ok(());
    }
    Err(h)
}

/// Why the agent is or is not about to run. Every gate, in one place, instead of five files.

// ── PUSH: who has earned an interrupt ────────────────────────────────────────────────────────
//
// The gates, and nothing else. Pure by design: `--selfcheck` drives this with synthetic boards
// exactly as it drives `emit`, so the rules that decide whether a phone buzzes at 02:00 are
// tested without a network, a phone, or a key.
//
// The governing asymmetry: the cost of a false positive is not the interruption, it is the
// PERMANENT loss of the channel. A muted app cannot be un-muted by a better algorithm. So every
// gate here fails closed, and the whole thing ships deliberately under-noisy.

/// A pane reduced to exactly what the gates need. Deliberately owned strings and no borrow of the
/// board: the caller assembles this from whatever it has, and the rules cannot reach for anything
/// they were not given.
#[derive(Clone, Debug)]
pub struct PaneFacts {
    pub session: String,
    pub pane: String,
    pub verdict: String,
    /// The FOREGROUND command. This is the field `board-readership` supplies, and without it
    /// "your agent is waiting for you" cannot be told from "the build is wedged" — which is the
    /// entire notification.
    pub cmd: Option<String>,
    pub stall_secs: u64,
    /// What the pane is asking, if it is asking anything. Evidence, never invented.
    pub prompt: Option<String>,
    /// A menu is on its screen: a question with choices, read off the pane rather than inferred.
    pub asks: bool,
    /// What it said when it finished, for an agent whose turn is over.
    pub finished: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Notification {
    /// `<session>:<pane>` — the cooldown identity, and what a tap deep-links to.
    pub key: String,
    pub session: String,
    pub pane: String,
    /// The DECISION, not the machine state.
    pub title: String,
    /// The evidence: what it actually said.
    pub body: String,
    /// What happens if you do nothing. The most calming content available, and omitted rather
    /// than guessed — an invented stake is worse than none.
    pub stakes: Option<String>,
}

/// The commands that mean a person is the bottleneck. A shell sitting at a prompt is idle; an
/// agent sitting at a prompt is waiting for you, and only the second is worth a buzz.
const INTERACTIVE_AGENTS: [&str; 5] = ["claude", "codex", "aider", "cursor-agent", "gemini"];

fn is_agent(cmd: Option<&str>) -> bool {
    cmd.map(|c| {
        let base = c.rsplit('/').next().unwrap_or(c);
        let word = base.split_whitespace().next().unwrap_or(base);
        INTERACTIVE_AGENTS.contains(&word)
    })
    .unwrap_or(false)
}

/// Have we already spent the interrupts this hour, or this day, allows?
///
/// **A ceiling being reached is a defect signal, not a valve working.** If the classifier were
/// right about what deserves a person it would not have four things to say in a day, so
/// `mars manager health` reports how often this fired rather than letting it drop things
/// quietly. Silent suppression would hide exactly the evidence that the gates upstream need
/// rewriting.
pub fn over_ceiling(
    last_sent: &std::collections::HashMap<String, u64>,
    ts: u64,
    t: &crate::tuning::Tuning,
) -> bool {
    let within = |window: u64| {
        last_sent.iter()
            .filter(|(k, &sent)| !k.starts_with(ASK) && ts.saturating_sub(sent) < window)
            .count() as u64
    };
    within(3600) >= t.push_max_per_hour || within(86_400) >= t.push_max_per_day
}

/// Marks a question's key apart from a stall's. The two are rationed separately.
const ASK: &str = "ask|";

/// An agent with a menu on its screen — *"Do you want to make this edit?"* — is not a guess about
/// silence, and the ration that suits guesses (ten minutes, one an hour) would drop most of them.
///
/// The same question is told once. While it stands unanswered the pane prints nothing, so a pane
/// silent since before the last notice is still asking what that notice said.
fn asking(panes: &[PaneFacts], last_sent: &std::collections::HashMap<String, u64>, ts: u64, t: &crate::tuning::Tuning) -> Option<Notification> {
    let recent = last_sent.iter().filter(|(k, &s)| k.starts_with(ASK) && ts.saturating_sub(s) < 3600).count() as u64;
    if recent >= t.push_ask_max_per_hour {
        return None;
    }
    panes.iter()
        .filter(|p| p.asks && is_agent(p.cmd.as_deref()))
        .filter(|p| p.stall_secs >= t.push_ask_secs && p.stall_secs <= t.push_stale_secs)
        .filter(|p| {
            let told = last_sent.get(&format!("{ASK}{}:{}", p.session, p.pane));
            told.is_none_or(|&at| p.stall_secs < ts.saturating_sub(at))
        })
        .max_by_key(|p| p.stall_secs)
        .map(|p| Notification {
            key: format!("{ASK}{}:{}", p.session, p.pane),
            session: p.session.clone(),
            pane: p.pane.clone(),
            title: format!("{} needs an answer in {}", p.cmd.as_deref().unwrap_or("your agent"), p.pane),
            body: p.prompt.clone().unwrap_or_default(),
            stakes: None,
        })
}

/// N1 — *your agent is waiting on you*.
///
/// `watched` is presence: you are already looking, so there is nothing to tell you. `last_sent`
/// is the per-pane cooldown, keyed on identity rather than content — the failure it exists for
/// wrote different words every single time.
///
/// Returns at most ONE notification per call. Two phones buzzing about two panes in the same
/// second is the shape of a system nobody trusts; the quieter one goes in the briefing.
pub fn push_candidate(
    panes: &[PaneFacts],
    watched: bool,
    last_sent: &std::collections::HashMap<String, u64>,
    ts: u64,
    t: &crate::tuning::Tuning,
) -> Option<Notification> {
    // Gate 0 — the feature is on at all.
    if !t.push_enabled {
        return None;
    }
    // Gate 4 — you are not already looking.
    if watched {
        return None;
    }
    if let Some(n) = asking(panes, last_sent, ts, t) {
        return Some(n);
    }
    // Gate 7 — THE PERSON, not the pane. Every gate below rations one workspace, and three
    // stalled workspaces each pass their own: the cooldown is keyed per pane, so a second
    // workspace notifies on the very next board frame a second later. What a reader
    // experiences is the total, so the total is what has to be bounded.
    //
    // Counted off `last_sent` rather than a new store, because the answer is already in it —
    // a second piece of state tracking the same events is a second one to keep in step.
    if over_ceiling(last_sent, ts, t) {
        return None;
    }
    let mut best: Option<(u64, Notification)> = None;
    for p in panes {
        // Gate 1 — someone is waiting on YOU. `blocked` was measured firing zero times across
        // 108 snapshots, so a push gated on that verdict would deliver nothing at all; the real
        // signal is a stall on a pane running an interactive agent.
        // An agent whose turn is over is the same silence, with its last words known.
        if (p.verdict != "stalled" && p.finished.is_none()) || !is_agent(p.cmd.as_deref()) {
            continue;
        }
        // Gate 2 — it has waited long enough to be real, not a flap.
        if p.stall_secs < t.push_min_stall_secs {
            continue;
        }
        // Gate 6 — and not so long that the moment has passed.
        if p.stall_secs > t.push_stale_secs {
            continue;
        }
        let key = format!("{}:{}", p.session, p.pane);
        // Gate 5 — not already said. Identity, not content.
        if let Some(prev) = last_sent.get(&key) {
            if ts.saturating_sub(*prev) < t.push_cooldown_secs {
                continue;
            }
        }
        let prompt = p.prompt.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let n = Notification {
            key,
            session: p.session.clone(),
            pane: p.pane.clone(),
            title: match prompt {
                _ if p.finished.is_some() => format!("{} finished in {}", p.cmd.as_deref().unwrap_or("your agent"), p.pane),
                Some(_) => format!("{} needs an answer in {}", p.cmd.as_deref().unwrap_or("your agent"), p.pane),
                None => format!("{} is waiting in {}", p.cmd.as_deref().unwrap_or("your agent"), p.pane),
            },
            body: p.finished.as_deref().or(prompt).unwrap_or("It has produced nothing for a while.").to_string(),
            // Derived, not invented: a stalled agent at a prompt genuinely does keep waiting, and
            // saying so is what converts an open loop into an informed choice to ignore it. With
            // no prompt on screen we do not know what happens next, so we say nothing.
            stakes: prompt.map(|_| "It will keep waiting — nothing expires.".to_string()),
        };
        // Oldest first among the eligible: the one that has been waiting longest has the best
        // claim on the single interrupt this call is allowed to spend.
        if best.as_ref().map(|(s, _)| p.stall_secs > *s).unwrap_or(true) {
            best = Some((p.stall_secs, n));
        }
    }
    best.map(|(_, n)| n)
}

/// What a filed report is, to a notification. Deliberately not `briefs::Brief` — this is the
/// deterministic half and it should not be able to reach for anything richer than these facts.
pub struct ReportFacts {
    pub id: String,
    pub title: String,
    /// `done` | `partial` | `blocked` | `rejected`, as the worker wrote it.
    pub outcome: String,
    pub met: usize,
    pub total: usize,
}

/// N2 — *the thing you asked to be told about is done*.
///
/// The measured failure this exists for: one brief was built end to end, met 11 of 11 criteria,
/// and sat as an open PR for twelve days while `main` moved 64 commits underneath it. Nothing
/// failed. No surface ever said it was waiting, so nobody landed it.
///
/// N1 is a person blocking a machine and outranks this by construction — the caller only reaches
/// here when no pane candidate won. A report blocks nothing, which is exactly why it is the one
/// that goes unnoticed: it is quiet, and it decays.
///
/// **The cooldown is keyed on the brief id, so this fires once per brief, ever.** A report does
/// not change once written; re-announcing it would be the memo-rewrite failure in another costume.
pub fn brief_push_candidate(
    reports: &[ReportFacts],
    watched: bool,
    last_sent: &std::collections::HashMap<String, u64>,
    ts: u64,
    t: &crate::tuning::Tuning,
) -> Option<Notification> {
    if !t.push_enabled || watched || over_ceiling(last_sent, ts, t) {
        return None;
    }
    for r in reports {
        let key = format!("brief:{}", r.id);
        if last_sent.contains_key(&key) {
            continue;
        }
        // The outcome word decides what to say, because the four are genuinely different errands
        // and a single "a brief finished" would send you to read the file to find out which.
        // `rejected` is the one most systems have no channel for at all: the worker is reporting
        // that the premise is wrong, and that is a finding, not a failure.
        let (title, body, stakes) = match r.outcome.as_str() {
            "done" if r.met == r.total => (
                format!("{} is built", r.title),
                format!("{}/{} criteria met. Ready to land.", r.met, r.total),
                Some("It will keep waiting — but the branch ages against main.".to_string()),
            ),
            "done" | "partial" => (
                format!("{} came back partial", r.title),
                format!("{} of {} criteria met.", r.met, r.total),
                Some("The unmet criteria carry into a continuation brief.".to_string()),
            ),
            "rejected" => (
                format!("{} was rejected", r.title),
                "The worker reports the premise is wrong and this should not be built.".to_string(),
                Some("Nothing was built. The brief stays open for you to judge.".to_string()),
            ),
            _ => (
                format!("{} is blocked", r.title),
                "The worker stopped and wrote down what it needs.".to_string(),
                Some("Nothing is running — a blocked worker stops rather than waits.".to_string()),
            ),
        };
        return Some(Notification {
            key,
            session: String::new(),
            // No pane. A brief is not a pane, and inventing one would deep-link the tap at
            // whatever happened to be in that slot — see `store.tsx`'s pane-less manager row for
            // the same choice made in the other direction.
            pane: String::new(),
            title,
            body,
            stakes,
        });
    }
    None
}

/// Strip everything that changes without the situation changing.
///
/// The single most expensive bug in this system's history was a memo that rewrote itself 50,570
/// times in seven days — and every rewrite had genuinely different text, so a content hash
/// admitted all of them. What varied was an elapsed-time phrase, a count and a path. What did not
/// vary was the situation: one pane, failed, for a week.
///
/// So novelty has to be measured on what remains after the moving parts are removed. Shared with
/// Package E's `why` comparison deliberately — two callers asking "is this actually different"
/// must not answer it two different ways.
pub fn normalize_for_novelty(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            // Any run of digits — and the unit stuck to it — becomes one token. "14m32s", "3 files"
            // and "1h19m" are the same shape of fact each time they are written.
            while chars.peek().is_some_and(|n| n.is_ascii_digit()) {
                chars.next();
            }
            while chars.peek().is_some_and(|n| matches!(n, 's' | 'm' | 'h' | 'd' | '%')) {
                chars.next();
            }
            out.push('#');
            continue;
        }
        if c == '/' {
            // A path is an identity, not a change. Collapse to its last component.
            let mut seg = String::new();
            while chars.peek().is_some_and(|n| !n.is_whitespace()) {
                seg.push(chars.next().unwrap());
            }
            out.push_str(seg.rsplit('/').next().unwrap_or(""));
            continue;
        }
        out.push(c.to_ascii_lowercase());
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Token overlap, 0.0–1.0. Used for board repetition, which `AGENTS.md` names as the single most
/// common failure — a memo whose body restates its own headline.
fn jaccard(a: &str, b: &str) -> f64 {
    use std::collections::HashSet;
    let ta: HashSet<&str> = a.split_whitespace().collect();
    let tb: HashSet<&str> = b.split_whitespace().collect();
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    ta.intersection(&tb).count() as f64 / ta.union(&tb).count() as f64
}

/// The same artifact, named two ways.
///
/// The archive files a memo under its bare title; the phone reports having seen `card-<title>-<ts>`
/// or `memo-<title>`. Joining them raw counts a memo that WAS read as never read, which turns the
/// most important guardrail here — written versus seen — into a number that always accuses. The
/// prefixes and the minted timestamp are packaging, not identity.
fn join_key(s: &str) -> String {
    let mut t = s.trim().to_ascii_lowercase();
    for p in ["card-", "memo-", "item-"] {
        if let Some(rest) = t.strip_prefix(p) {
            t = rest.to_string();
            break;
        }
    }
    // A trailing unix timestamp is when this card was minted, not which memo it is.
    if let Some((head, tail)) = t.rsplit_once('-') {
        if tail.len() >= 9 && tail.chars().all(|c| c.is_ascii_digit()) {
            t = head.to_string();
        }
    }
    t
}

/// One artifact target's write history, for the guardrails.
#[derive(Default)]
struct TargetStats {
    writes: usize,
    versions: std::collections::HashSet<String>,
    novel: usize,
    last_norm: Option<String>,
    repetition: Vec<f64>,
    first_ts: u64,
    last_ts: u64,
}

/// How many live panes have a description somebody could read, and how stale the worst one is.
///
/// Pure over a directory so the rule can be tested rather than trusted — and the rule is the whole
/// point. A pane can hold both `<n>.md` (written by the agent) and `<n>.computed.md` (the
/// deterministic floor). **Only the first counts.** The floor exists so that silence is
/// survivable, not so that it can pass for speech, and conflating them is exactly how this system
/// went fifteen days with nothing readable while every surface looked populated.
///
/// "Described" also means described RECENTLY. A note from yesterday about a pane that has moved
/// since is not coverage, it is a stale claim wearing coverage's face.
pub fn coverage_of(sessions_root: &Path) -> (usize, usize, Option<u64>) {
    let (mut described, mut live, mut oldest) = (0usize, 0usize, None::<u64>);
    let Ok(rd) = std::fs::read_dir(sessions_root) else { return (0, 0, None) };
    for sess in rd.flatten() {
        let Ok(panes) = std::fs::read_dir(sess.path().join("workspaces")) else { continue };
        for f in panes.flatten() {
            let name = f.file_name().to_string_lossy().to_string();
            if !name.ends_with(".md") || name.ends_with(".computed.md") {
                continue;
            }
            live += 1;
            let age = f
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs())
                .unwrap_or(u64::MAX);
            if age < 2 * 3600 {
                described += 1;
            }
            oldest = Some(oldest.map_or(age, |o: u64| o.max(age)));
        }
    }
    (described, live, oldest)
}

/// TIER-0 GUARDRAILS — deterministic, free, no model and no human.
///
/// Every number here is computed from files the system already writes. The point is that a
/// week-long silent failure becomes a line somebody reads: the 50,570-write memo was visible in
/// this data from its first hour, and nothing was looking.
pub fn health_report(ts: u64) -> Result<String> {
    let Some(repo) = repo_dir() else { anyhow::bail!("no manager repo") };
    let mut out = String::new();
    out.push_str("manager health — tier-0 guardrails\n\n");

    // What was WRITTEN: every archived artifact version, last 24h.
    let mut targets: std::collections::HashMap<String, TargetStats> = std::collections::HashMap::new();
    let cutoff = ts.saturating_sub(24 * 3600);
    let arch = repo.join("archive");
    if let Ok(rd) = std::fs::read_dir(&arch) {
        for e in rd.flatten() {
            let Ok(body) = std::fs::read_to_string(e.path()) else { continue };
            for line in body.lines() {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                let at = v["at_ts"].as_u64().unwrap_or(0);
                if at < cutoff {
                    continue;
                }
                let Some(title) = v["title"].as_str().or_else(|| v["kind"].as_str()) else { continue };
                let text = v["text"].as_str().unwrap_or("");
                let st = targets.entry(join_key(title)).or_default();
                st.writes += 1;
                if let Some(ver) = v["version"].as_str() {
                    st.versions.insert(ver.to_string());
                }
                let norm = normalize_for_novelty(text);
                if st.last_norm.as_deref() != Some(norm.as_str()) {
                    st.novel += 1;
                }
                st.last_norm = Some(norm);
                // The headline against the body it introduces — a memo restating its own board row.
                let (head, body_rest) = text.split_once('\n').unwrap_or((text, ""));
                if !body_rest.trim().is_empty() {
                    st.repetition.push(jaccard(
                        &normalize_for_novelty(head),
                        &normalize_for_novelty(body_rest),
                    ));
                }
                if st.first_ts == 0 || at < st.first_ts {
                    st.first_ts = at;
                }
                st.last_ts = st.last_ts.max(at);
            }
        }
    }

    // What was SEEN: distinct versions of each target that reached a human.
    let mut seen: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    // Interrupts the machine-wide ceiling dropped. Counted in the same pass as impressions
    // because it is the same file and a second read of it would drift.
    let mut ceiling_hits = 0usize;
    if let Ok(body) = std::fs::read_to_string(repo.join("events.jsonl")) {
        for line in body.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if v["kind"].as_str() == Some("push_ceiling")
                && v["at_ts"].as_u64().unwrap_or(0) >= cutoff
            {
                ceiling_hits += 1;
            }
            if v["kind"].as_str() != Some("seen") {
                continue;
            }
            let Some(t) = v["target"].as_str() else { continue };
            seen.entry(join_key(t))
                .or_default()
                .insert(v["version"].as_str().unwrap_or("").to_string());
        }
    }

    if targets.is_empty() {
        out.push_str("  no artifacts written in the last 24h — nothing to judge\n");
        return Ok(out);
    }

    let mut rows: Vec<(&String, &TargetStats)> = targets.iter().collect();
    rows.sort_by_key(|(_, st)| std::cmp::Reverse(st.writes));

    out.push_str("  target                       writes  seen  amp   novelty  repeat  unread\n");
    let mut defects: Vec<String> = Vec::new();
    for (title, st) in rows.iter().take(12) {
        let nseen = seen.get(*title).map(|s| s.len()).unwrap_or(0);
        // Written versus read. Rewriting what nobody has read is waste by definition, and this is
        // the ratio that would have caught the 50,570 on day one.
        let amp = if nseen == 0 { st.writes as f64 } else { st.writes as f64 / nseen as f64 };
        let novelty = st.novel as f64 / st.writes.max(1) as f64;
        let repeat = if st.repetition.is_empty() {
            0.0
        } else {
            st.repetition.iter().sum::<f64>() / st.repetition.len() as f64
        };
        let unread = if nseen == 0 && st.last_ts > 0 { coarse_age(ts.saturating_sub(st.first_ts)) } else { "—".into() };
        out.push_str(&format!(
            "  {:<28} {:>6} {:>5} {:>5.0} {:>8.0}% {:>6.2} {:>7}\n",
            title.chars().take(28).collect::<String>(),
            st.writes, nseen, amp, novelty * 100.0, repeat, unread
        ));
        if amp > 100.0 {
            defects.push(format!("{title}: {amp:.0}:1 write amplification — a defect, full stop"));
        }
        if st.writes >= 10 && novelty < 0.20 {
            defects.push(format!("{title}: {:.0}% novelty — churning, not changing", novelty * 100.0));
        }
        if repeat > 0.5 {
            defects.push(format!("{title}: body restates its own headline ({repeat:.2} overlap)"));
        }
        if nseen == 0 && st.writes >= 10 {
            defects.push(format!("{title}: rewritten {} times, never once seen", st.writes));
        }
    }

    // ── COVERAGE, UNDESCRIBED AGE, SUPPRESSION CENSUS ────────────────────────────────────────
    //
    // The three metrics that turn "the manager went quiet" from something noticed days later into
    // a line. All three are counts over data already on disk: the notes themselves, and the
    // `skipped: [{session, why}]` the run receipts have always carried.
    //
    // The census is the interesting one. It answers "what is this system deliberately NOT doing,
    // and how often" — a question nothing could ask before, and the one that would have named the
    // `focused` rule on its first day rather than after it had silently excluded the busiest pane
    // for weeks.
    {
        let sessions_root = crate::sys::paths::home_dir().map(|h| h.join(".mars").join("sessions"));
        let (described, live, oldest) = sessions_root
            .as_deref()
            .map(coverage_of)
            .unwrap_or((0, 0, None));
        if live > 0 {
            out.push_str(&format!(
                "\n  coverage          {described}/{live} panes described in the last 2h\n"
            ));
            if let Some(o) = oldest {
                out.push_str(&format!("  undescribed age   {} (oldest note)\n", coarse_age(o)));
            }
            if described == 0 {
                defects.push(format!(
                    "no pane described in the last 2h — {live} live, the deterministic floor is \
                     carrying the board alone"
                ));
            }
        }

        // The census, from receipts the manager already writes.
        let mut census: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        if let Ok(rd) = std::fs::read_dir(repo.join("runs")) {
            let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
            files.sort();
            for f in files.iter().rev().take(12) {
                let Ok(body) = std::fs::read_to_string(f) else { continue };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else { continue };
                for sk in v["skipped"].as_array().into_iter().flatten() {
                    let why = sk["why"].as_str().unwrap_or("");
                    // Bucket by the FIRST few words. A reason carrying an elapsed time is a
                    // different string every run and would census as one-of-each — the same
                    // time-varying-text defect this file already normalises for novelty.
                    let key: String = why.split_whitespace().take(4).collect::<Vec<_>>().join(" ");
                    let key = if key.is_empty() { "(no reason given)".into() } else { key };
                    *census.entry(key).or_default() += 1;
                }
            }
        }
        if !census.is_empty() {
            let mut rows: Vec<_> = census.into_iter().collect();
            rows.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
            out.push_str("\n  suppression census, last 12 runs\n");
            for (why, n) in rows.iter().take(6) {
                out.push_str(&format!("    {n:>3}  {}\n", why.chars().take(58).collect::<String>()));
            }
        }
    }

    // Briefing staleness — both halves already exist on disk.
    if let Ok(m) = std::fs::metadata(repo.join("mission_briefing.md")) {
        if let Some(age) = m.modified().ok().and_then(|t| t.elapsed().ok()) {
            out.push_str(&format!("\n  briefing written {} ago\n", coarse_age(age.as_secs())));
        }
    }

    // LABELLED ABSENCE, like every other metric here: a zero that is printed is a measurement,
    // and a line that is missing is indistinguishable from a feature that never ran.
    out.push_str(&format!(
        "\n  interrupts suppressed by the ceiling, last 24h: {ceiling_hits}\n"
    ));
    if ceiling_hits > 0 {
        // Deliberately a defect rather than a note. The ceiling working is the classifier
        // failing: if it were right about what deserves a person, it would not have had this
        // much to say.
        defects.push(format!(
            "the interrupt ceiling dropped {ceiling_hits} notification(s) — the gates upstream \
             are letting through more than a person should be asked to read"
        ));
    }

    out.push('\n');
    if defects.is_empty() {
        out.push_str("  no tier-0 defects\n");
    } else {
        out.push_str("  DEFECTS\n");
        for d in defects {
            out.push_str(&format!("    ✗ {d}\n"));
        }
    }
    Ok(out)
}

pub fn status_report(ts: u64) -> Result<String> {
    let Some(repo) = repo_dir() else { anyhow::bail!("no manager repo") };
    let live = live_session_names();
    let pending: usize = live
        .iter()
        .filter_map(|n| existing_session_dir(n))
        .map(|d| snapshots_after(&d, None).len())
        .sum();
    let last = std::fs::metadata(last_run_path(&repo))
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let (ok, total, timing) = run_tally(&repo);
    let mut s = String::new();
    s.push_str(&format!("repo          {}\n", repo.display()));
    s.push_str(&format!("agent         {}\n", if agent_enabled(&repo) { "ON" } else { "OFF — touch agent.enabled" }));
    s.push_str(&format!(
        "orders        {}\n",
        match orders_after_upgrade(&repo) {
            None => "in sync".to_string(),
            Some(rel) => format!("DRIFT — {rel} differs at the current version; the next run will refuse until it is blessed"),
        }
    ));
    // AUTONOMY, AND WHETHER THE FILE THAT GRANTS IT IS CURRENT.
    //
    // `policy.md` is the human's and is scaffolded once, never overwritten — so an install that
    // predates a new permission keeps a file that does not mention it, and the human reads their
    // own policy file and sees no autopilot setting at all. Silently defaulting is correct and
    // silently defaulting *without saying so* is how a file stops describing the system it
    // governs. Reported, never repaired: writing to it here would break the one ownership rule
    // this document depends on.
    let pol = read_policy(&repo);
    s.push_str(&format!("autopilot     {}\n", match (pol.autopilot, autopilot_paused(&repo)) {
        (true, false) => "ON — the manager may assign and land".to_string(),
        (true, true) => "PAUSED from a phone — rm autopilot.paused to resume".to_string(),
        (false, _) => "off — set `autopilot: true` in policy.md".to_string(),
    }));
    let live_policy = std::fs::read_to_string(repo.join("policy.md")).unwrap_or_default();
    let missing: Vec<&str> = POLICY_KEYS
        .iter()
        .copied()
        .filter(|k| !live_policy.lines().any(|l| l.trim().starts_with(&format!("{k}:"))))
        .collect();
    if !missing.is_empty() {
        s.push_str(&format!(
            "policy        {} not named in your policy.md — running the safe default for each. Copy them from the shipped template, or delete the file to re-scaffold it.\n",
            missing.join(", ")
        ));
    }
    s.push_str(&format!("live sessions {}\n", if live.is_empty() { "(none)".into() } else { live.join(", ") }));
    s.push_str(&format!("snapshots     {pending} on disk\n"));
    s.push_str(&format!("open batch    {}\n", open_batch(&repo).map(|p| p.file_name().unwrap_or_default().to_string_lossy().to_string()).unwrap_or_else(|| "(none)".into())));
    s.push_str(&format!("last run      {}\n", last.map(|t| format!("{} ago", human_age(ts.saturating_sub(t)))).unwrap_or_else(|| "never (floor open)".into())));
    s.push_str(&format!("lock          {}\n", if repo.join("agent.lock").exists() { "held" } else { "free" }));
    s.push_str(&format!("runs          {ok}/{total} clean · {timing}\n"));
    let arch = repo.join("archive");
    let (days, records) = std::fs::read_dir(&arch)
        .map(|rd| {
            rd.flatten().fold((0usize, 0usize), |(d, r), e| {
                let n = std::fs::read_to_string(e.path()).unwrap_or_default().lines().count();
                (d + 1, r + n)
            })
        })
        .unwrap_or((0, 0));
    s.push_str(&format!("archive       {records} kept over {days} day(s) → {}\n", arch.display()));
    let ev = std::fs::read_to_string(events_path(&repo)).unwrap_or_default();
    let seen = ev.lines().filter(|l| l.contains("\"seen\"")).count();
    s.push_str(&format!("events        {} recorded · {seen} impression(s)\n", ev.lines().count()));
    Ok(s)
}

// ── Pane output: what the agent was starved of ───────────────────────────────────────────
//
// A snapshot used to carry a pane's name, verdict and age, and nothing else — so a briefing could
// only restate the status LED, and the deterministic sentence did that better for free. These
// give the model something a model is actually good at: reading output and deciding what matters.

/// Strip ANSI so the agent reads text rather than escape codes. Rows arrive formatted because the
/// same log feeds the phone's scrollback, which does want them.
pub fn plain(row: &[u8]) -> String {
    // Collect BYTES and decode once at the end. Casting each byte to a char treats UTF-8 as
    // latin-1, so every box-drawing glyph and arrow in a terminal turns into mojibake — which is
    // what the agent would then have been asked to read.
    let mut out: Vec<u8> = Vec::with_capacity(row.len());
    let mut i = 0;
    while i < row.len() {
        if row[i] == 0x1b {
            i += 1;
            if i < row.len() && row[i] == b'[' {
                i += 1;
                while i < row.len() && !row[i].is_ascii_alphabetic() {
                    i += 1;
                }
            }
            i += 1;
            continue;
        }
        out.push(row[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).trim_end().to_string()
}

/// What is new in `now` that was not in `prev` — the delta for a pane that REPAINTS rather than
/// scrolls, where the line log sees nothing at all.
///
/// Two shapes have to work and they want opposite algorithms. A pane that scrolls shifts its whole
/// window up, so the new lines are a suffix and the old ones reappear shifted; a pane that
/// repaints rewrites arbitrary rows in place. The overlap scan handles the first — find the
/// longest prefix of `now` that is a suffix of `prev` and take what follows. Falling back to a
/// set difference handles the second, and also a screen that changed completely.
///
/// A blank result is meaningful and must stay possible: it is how the agent is told a pane really
/// has not moved, which is the licence to skip it.
pub fn tail_delta(prev: &[String], now: &[String]) -> Vec<String> {
    if prev.is_empty() {
        return now.to_vec();
    }
    // Scrolled: the top of `now` is the bottom of `prev`. Longest overlap wins, so a repeated
    // line cannot make a short accidental match beat the real one.
    for keep in (1..=prev.len().min(now.len())).rev() {
        if prev[prev.len() - keep..] == now[..keep] {
            return now[keep..].to_vec();
        }
    }
    // Repainted, or replaced outright: whatever is on screen that was not before, in order.
    let before: std::collections::HashSet<&String> = prev.iter().collect();
    now.iter().filter(|l| !before.contains(l)).cloned().collect()
}

/// What is worth acting on, pulled out of the text by pattern rather than by judgement.
///
/// Everything here is arithmetic: a shell prompt, an exit code, a `[y/N]`, a compiler error, a
/// test tally. Pushing it below the model is the same move that made the deterministic floor
/// work, one level up — and it makes citations precise, because a claim can point at an extracted
/// signal instead of a line number in a blob.
/// The number immediately preceding `word`, e.g. `3` in "3 failed".
///
/// Must be ADJACENT, and the last such match wins. Splitting on the word and taking the trailing
/// digits of whatever came before matched the wrong thing on the common line
/// `test result: FAILED. 118 passed; 3 failed` — the first " failed" there is part of the verdict,
/// with no number in front of it at all.
fn count_before(line: &str, word: &str) -> Option<u64> {
    let mut found = None;
    let mut from = 0;
    while let Some(at) = line[from..].find(word) {
        let end = from + at;
        let digits: String = line[..end].chars().rev().take_while(|c| c.is_ascii_digit())
            .collect::<Vec<_>>().into_iter().rev().collect();
        if let Ok(n) = digits.parse() {
            found = Some(n);
        }
        from = end + word.len();
    }
    found
}

pub fn signals(tail: &[String], delta: &[String]) -> serde_json::Value {
    let all: Vec<&String> = delta.iter().chain(tail.iter()).collect();
    let mut errors: Vec<String> = Vec::new();
    let mut prompt: Option<String> = None;
    let mut passed: Option<u64> = None;
    let mut failed: Option<u64> = None;
    let mut exit: Option<i64> = None;

    for line in &all {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        let low = l.to_ascii_lowercase();
        if errors.len() < 5
            && (low.starts_with("error") || low.contains("error[") || low.starts_with("panicked at")
                || low.starts_with("fatal:") || low.contains("failed to compile"))
        {
            errors.push(l.chars().take(160).collect());
        }
        // A question the engineer has to answer is the single most actionable thing on a board.
        if prompt.is_none() && (l.contains("[y/N]") || l.contains("[Y/n]") || l.contains("(y/n)")) {
            prompt = Some(l.chars().take(160).collect());
        }
        if let Some(n) = count_before(&low, " passed") {
            passed = Some(n);
        }
        if let Some(n) = count_before(&low, " failed") {
            failed = Some(n);
        }
        if let Some(rest) = low.strip_prefix("exit code ").or_else(|| low.strip_prefix("exit status ")) {
            exit = rest.trim().parse().ok();
        }
    }

    let mut out = serde_json::Map::new();
    if !errors.is_empty() {
        out.insert("errors".into(), serde_json::json!(errors));
    }
    if let Some(p) = prompt {
        out.insert("prompt".into(), serde_json::json!(p));
    }
    if let Some(e) = exit {
        out.insert("exit".into(), serde_json::json!(e));
    }
    if passed.is_some() || failed.is_some() {
        out.insert("counts".into(), serde_json::json!({ "passed": passed, "failed": failed }));
    }
    serde_json::Value::Object(out)
}

// ── Rover's chat: a real Claude Code session ─────────────────────────────────────────────
//
// Not the LLM proxy this started as. The proxy borrowed `AgentConfig::from_env`, which is built
// for the per-workspace MAP call — 512 tokens, cheapest model, no tools — and it billed the API
// key, which on this machine has too little credit for anything but haiku.
//
// `claude -p` sidesteps all of it. It runs on the claude.ai subscription (the same scrub `run.sh`
// does: an API key in the environment silently takes precedence and fails when empty), it can
// actually READ the repo it is being asked about, and `--resume` gives the thread continuity that
// a stateless proxy could never have.
//
// It shares the manager's memory by sharing its filesystem — beliefs and projects read directly,
// notes appended to an inbox the manager folds in. One writer per file, as everywhere else.

fn chat_thread_path(session: &str) -> Option<PathBuf> {
    existing_session_dir(session).map(|d| d.join("chat.json"))
}

fn chat_thread_id(session: &str) -> Option<String> {
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(chat_thread_path(session)?).ok()?).ok()?;
    v["thread"].as_str().filter(|s| !s.is_empty()).map(String::from)
}

fn remember_chat_thread(session: &str, thread: &str, ts: u64) {
    if let Some(p) = chat_thread_path(session) {
        let _ = std::fs::write(&p, serde_json::json!({
            "thread": thread, "at": iso(ts), "at_ts": ts,
        }).to_string());
    }
}

/// Read-only. The chat reaches this machine from a phone over a public tunnel, so it gets to LOOK
/// and nothing else; every effect is a proposal the engineer taps. `--tools` is what limits it:
/// `--allowedTools` only skips the permission prompt, and left the chat able to message other
/// agents. The user's connectors are tools too, and only `--strict-mcp-config` leaves them out.
pub const CHAT_LIMITS: [&str; 5] =
    ["--tools", "Read,Grep,Glob", "--allowedTools", "Read,Grep,Glob", "--strict-mcp-config"];

/// One chat turn, streamed. `on_delta` is called with the answer so far as it arrives.
///
/// Blocking and one-shot per message, exactly like a manager run — the agent's memory is on disk
/// and in `--resume`, so nothing is lost by each turn being a fresh process.
///
/// Streaming is not a nicety at this latency. A bare turn costs ~4.3s of process start, auth and
/// first token before anything can be said at all, and one that reads files reaches 13s. Held
/// back until complete, that is a surface that looks broken; released as it arrives, the same
/// answer starts appearing almost immediately.
pub fn rover_chat_stream(
    session: &str,
    message: &str,
    target: &str,
    ts: u64,
    mut on_delta: impl FnMut(&str),
    mut on_stage: impl FnMut(&str),
) -> (String, bool) {
    let Some(repo) = repo_dir() else { return ("no manager repo".into(), false) };
    let cwd = session_cwd(session).or_else(dirs_home);

    let mut prompt = String::new();
    if !target.trim().is_empty() {
        prompt.push_str(&format!("{target}\n\n"));
    }
    prompt.push_str(message);

    let mut cmd = std::process::Command::new("claude");
    // The env scrub is load-bearing, not hygiene: a key in the environment takes precedence over
    // the subscription and fails outright when it has no credit — which is exactly the state this
    // machine is in, and why the LLM proxy could not use a decent model.
    cmd.env_remove("ANTHROPIC_API_KEY").env_remove("ANTHROPIC_AUTH_TOKEN");
    cmd.arg("-p").arg(&prompt)
        .arg("--output-format").arg("stream-json")
        .arg("--include-partial-messages")
        .arg("--verbose")
        .args(CHAT_LIMITS)
        // The same model the manager runs, at the same effort — one agent, one brain, and no
        // reason for the two halves of Rover to reason differently about the same machine.
        //
        // EFFORT is the lever, not the model tier. To first token, measured here:
        //   sonnet-5 low     2.6s
        //   sonnet-5 medium  3.6s   ← this
        //   haiku-4-5        ~3-7s, and a weaker answer
        //   fable-5 (default) 7-10s
        //   sonnet-4-5       11.7s
        // Reaching for a smaller model was the obvious move and the wrong one: capping effort on
        // a good model beats swapping in a lesser one, and costs nothing in quality of judgement.
        .arg("--model")
        .arg(std::env::var("MARS_ROVER_MODEL").unwrap_or_else(|_| "claude-sonnet-5".into()))
        .arg("--effort")
        .arg(std::env::var("MARS_ROVER_EFFORT").unwrap_or_else(|_| "medium".into()))
        .arg("--append-system-prompt").arg(include_str!("manager_docs/rover_chat.md"))
        // The manager's memory: beliefs, projects, the archive. Shared by sharing the filesystem.
        .arg("--add-dir").arg(repo.display().to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // F4 — THE SESSION TREE, read-only by allow-list.
    //
    // Rover was asked, in its own words, whether it could see the other sessions and answered
    // "no — read-only, restricted to ~/.mars/manager/". So the companion that is supposed to know
    // what the machine is doing could not read the machine. This grants no new authority: the
    // tools are still Read/Grep/Glob, and an allow-listed directory is exactly what those already
    // operate under. Without it, cross-session context and recall are impossible rather than
    // merely unbuilt.
    if let Some(sessions) = crate::sys::paths::home_dir().map(|h| h.join(".mars").join("sessions")) {
        if sessions.is_dir() {
            cmd.arg("--add-dir").arg(sessions.display().to_string());
        }
    }
    if let Some(t) = chat_thread_id(session) {
        cmd.arg("--resume").arg(t);
    }
    // F5 — A CONSTANT WORKING DIRECTORY.
    //
    // This was the session's own cwd, and Claude Code auto-loads CLAUDE.md from wherever it is
    // told to stand. So every phone question carried the repo's AGENTS.md — build, test, lint and
    // commit conventions written for an agent that edits code — plus the human's personal global
    // rules, about 17KB of instructions for a job Rover is not doing. It said so itself when
    // asked: "those files assume a full coding agent; I'm read-only, so none of that is
    // actionable here."
    //
    // The reason it belongs on the critical path is subtler than the noise or the privacy. cwd
    // varies per session, so the auto-loaded text varies per session, so the cached system prefix
    // is DIFFERENT for every session on the machine — and one session's warm-up cannot warm
    // another no matter what the warm flag does. A constant directory makes the prefix identical
    // across the host, which is what makes warming shared and the digest in Phase 6 cacheable.
    //
    // The project stays readable: it is passed as an allow-listed directory instead, so the
    // capability is preserved and only the auto-loaded instructions are dropped.
    if let Some(d) = &cwd {
        cmd.arg("--add-dir").arg(d.display().to_string());
    }
    let neutral = crate::sys::paths::home_dir().map(|h| h.join(".mars").join("rover"));
    if let Some(n) = &neutral {
        let _ = std::fs::create_dir_all(n);
        cmd.current_dir(n);
    } else if let Some(d) = &cwd {
        cmd.current_dir(d); // no home directory to stand in; the old behaviour beats failing
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (format!("could not start claude: {e}"), false),
    };
    let Some(stdout) = child.stdout.take() else {
        return ("claude produced no output stream".into(), false)
    };

    let mut text = String::new();
    let mut err: Option<String> = None;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        match v["type"].as_str() {
            // The id arrives in the FIRST event, before any answer — so a turn that dies halfway
            // still leaves a thread the next message continues rather than starting beside.
            Some("system") => {
                if let Some(id) = v["session_id"].as_str().filter(|s| !s.is_empty()) {
                    remember_chat_thread(session, id, ts);
                }
            }
            // What it is DOING. The wait is not generation — measured on this machine, text
            // arrives at 7.22s and finishes at 7.24s, so the answer streams in 20ms and the seven
            // seconds before it are thinking and reading files. Tokens alone therefore fix almost
            // nothing; saying which file it opened is what makes the wait legible.
            Some("assistant") => {
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] != "tool_use" {
                        continue;
                    }
                    let tool = block["name"].as_str().unwrap_or("");
                    let what = block["input"]["file_path"].as_str()
                        .or_else(|| block["input"]["pattern"].as_str())
                        .or_else(|| block["input"]["path"].as_str())
                        .unwrap_or("");
                    let short = what.rsplit('/').next().unwrap_or(what);
                    on_stage(&match (tool, short) {
                        ("Read", f) if !f.is_empty() => format!("reading {f}"),
                        ("Grep", p) if !p.is_empty() => format!("searching for {p}"),
                        ("Glob", p) if !p.is_empty() => format!("looking for {p}"),
                        (t, _) => format!("{}…", t.to_lowercase()),
                    });
                }
            }
            Some("stream_event") => {
                let ev = &v["event"];
                // TEXT deltas only. The model also streams `thinking` and `signature` deltas, and
                // forwarding those would put its private reasoning on the engineer's phone.
                if ev["type"] == "content_block_delta" && ev["delta"]["type"] == "text_delta" {
                    if let Some(t) = ev["delta"]["text"].as_str() {
                        text.push_str(t);
                        on_delta(&text);
                    }
                }
            }
            Some("result") => {
                if v["is_error"].as_bool().unwrap_or(false) {
                    err = v["result"].as_str().map(|s| s.to_string());
                }
                // The result carries the complete text; prefer it over the accumulation, which can
                // miss a delta if the stream hiccuped.
                if let Some(r) = v["result"].as_str().filter(|s| !s.trim().is_empty()) {
                    text = r.to_string();
                }
            }
            _ => {}
        }
    }
    let status = child.wait().ok();
    let text = text.trim().to_string();
    let failed = err.or_else(|| {
        text.is_empty().then(|| {
            let mut said = String::new();
            let _ = child.stderr.take().map(|mut s| s.read_to_string(&mut said));
            if said.trim().is_empty() { format!("claude exited {status:?} with no answer") } else { said.trim().to_string() }
        })
    });
    if let Some(e) = failed {
        // Its conversation is gone: cleaned up, or never saved because the first turn failed.
        // Asked for again it would fail every question from here on, so the chat starts over.
        let gone = e.contains("No conversation found");
        if gone && chat_thread_path(session).is_some_and(|p| std::fs::remove_file(p).is_ok()) {
            return rover_chat_stream(session, message, target, ts, on_delta, on_stage);
        }
        return (e.chars().take(400).collect(), false);
    }
    (text, true)
}

/// How long a cold turn takes, so the phone can warm Rover on connection instead of making
/// somebody wait for it after they have already asked.
/// Split a ```do fence off the end of an answer into proposals the phone can render as buttons.
///
/// Returns the prose with the block removed, and one JSON object per accepted line. Rover cannot
/// execute anything, so this is the entire mechanism by which it reaches the machine: it writes a
/// suggestion, this turns it into a card, and a human's finger is the only thing that runs it.
///
/// Deliberately strict, because the model is summarising output that any program on the host can
/// write into — a proposal is untrusted text that merely arrived by a trusted route:
///
/// - Unknown verbs and missing required fields are DROPPED, not passed along for the phone to
///   puzzle over. A card nobody can explain is worse than no card.
/// - `run` carries a command and nothing else. Where it runs is decided by what the captain has
///   selected on their phone, so the one parameter worth keeping away from the model is aim.
/// - Three at most. The cap is here rather than only in the prompt because a prompt is a request
///   and this is a guarantee.
pub fn split_proposals(answer: &str) -> (String, Vec<serde_json::Value>) {
    let Some(start) = answer.rfind("```do") else { return (answer.to_string(), Vec::new()) };
    let rest = &answer[start + 5..];
    let body = match rest.find("```") {
        Some(end) => &rest[..end],
        // An unterminated fence still means the prose ended here — the model was cut off mid-block,
        // and showing the captain half a JSON object would be worse than showing none.
        None => rest,
    };
    let mut out = Vec::new();
    for (i, line) in body.lines().map(str::trim).filter(|l| !l.is_empty()).enumerate() {
        if out.len() >= 3 {
            break;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty());
        let why = get("why").unwrap_or("").to_string();
        let id = format!("p{i}");
        match v.get("verb").and_then(|x| x.as_str()) {
            Some("open") => {
                if let Some(path) = get("path") {
                    out.push(serde_json::json!({ "id": id, "verb": "open", "path": path, "why": why }));
                }
            }
            Some("workspace") => {
                out.push(serde_json::json!({
                    "id": id, "verb": "workspace", "name": get("name").unwrap_or(""), "why": why
                }));
            }
            // Rename the WORKSPACE this question is about — the tab, not the session. Session
            // lifecycle stays withdrawn by the captain's earlier ruling; a workspace called
            // "terminal 3" that has spent two hours on a migration is the case that ruling was
            // never about, and the agent is the thing that knows what it has been doing.
            //
            // It may say WHICH workspace ("rename terminal 1"), by the number it was listed under.
            // The card shows the old name beside the new one. Without it, the one on screen.
            Some("rename") => {
                if let Some(name) = get("name") {
                    let mut p = serde_json::json!({ "id": id, "verb": "rename", "name": name, "why": why });
                    if let Some(to) = get("to") {
                        p["to"] = serde_json::json!(to);
                    }
                    out.push(p);
                }
            }
            // Words for an agent, and a task for a new one. The model says who it thinks was meant;
            // `aim::ground` checks that against what is really running, and the card shows it.
            Some("tell") => {
                if let (Some(to), Some(text)) = (get("to"), get("text")) {
                    out.push(serde_json::json!({ "id": id, "verb": "tell", "to": to, "text": text, "why": why }));
                }
            }
            Some("start") => {
                if let (Some(project), Some(task)) = (get("project"), get("task")) {
                    out.push(serde_json::json!({
                        "id": id, "verb": "start", "project": project, "task": task, "why": why
                    }));
                }
            }
            Some("run") => {
                if let Some(cmd) = get("cmd") {
                    out.push(serde_json::json!({ "id": id, "verb": "run", "cmd": cmd, "why": why }));
                }
            }
            // `session` was a verb briefly and was WITHDRAWN by the captain's ruling: session
            // lifecycle belongs to the fleet page's own controls, not to the conversation. The
            // parser drops it like any unknown verb, which also disarms an older bridge's doc
            // still advertising it. (`rename` fell with it and has since been readmitted for
            // workspaces only — see the arm above.)
            // END this session. The one destructive verb, and it carries no aim by
            // construction: only the session this conversation is about can be ended, and the
            // captain's card says its name in red before the gesture that means it.
            Some("close") => {
                out.push(serde_json::json!({ "id": id, "verb": "close", "why": why }));
            }
            // A memo, offered instead of written: the agent may not touch the manager's files,
            // but the captain saving a note is one press. This is the "leave a note for your
            // future self" promise from the persona doc, made mechanical.
            Some("note") => {
                if let Some(body) = get("body") {
                    out.push(serde_json::json!({
                        "id": id, "verb": "note", "name": get("name").unwrap_or("note"), "body": body, "why": why
                    }));
                }
            }
            _ => {}
        }
    }
    (answer[..start].trim_end().to_string(), out)
}

/// Returns the ramp in ms, and the failure reason if the warm-up did not actually work.
///
/// The reason is the whole point. The warm-up used to discard its result, so a host with no
/// `claude` on PATH — or an expired login — reported the agent ready, put the mark on the phone,
/// and failed only once somebody asked it something. A control that appears and then does not work
/// is worse than one that never appears, because it spends trust to deliver the same nothing.
pub fn rover_warm(session: &str, ts: u64) -> (u64, Option<String>) {
    let t0 = std::time::Instant::now();
    // A TRIVIAL warm-up. It pays the ~1s of process start and auth and nothing else.
    //
    // Priming it with the manager's memory was tried and is measurably worse: reading beliefs.md
    // into the thread made every later turn re-process that context, and the first real question
    // went from 6.3s to 15.0s. Context size dominates here — more than the model, more than tool
    // calls — so the thread is kept small on purpose and each question carries only the one
    // workspace it is actually about.
    let (msg, ok) = rover_chat_stream(session, "Reply with exactly: ready", "", ts, |_| {}, |_| {});
    let ms = t0.elapsed().as_millis() as u64;
    (ms, if ok { None } else { Some(msg) })
}

/// Every session directory on disk, live or not — a target may name a pane in any of them.
fn read_all_session_dirs() -> Vec<PathBuf> {
    sessions_root()
        .and_then(|r| std::fs::read_dir(r).ok())
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
        .unwrap_or_default()
}

/// Everything known about one targeted thing, as plain text for a prompt.
///
/// The chat is only as good as this. A model asked "why did it fail?" with nothing attached will
/// produce a fluent guess, which is worse than no answer — so this gathers what is actually true:
/// the manager's own note, and the pane's most recent output.
///
/// Deliberately bounded. The tail is capped and the note is already short by contract, so an
/// answer costs the same whether the pane printed ten lines or ten million — the manager's own
/// discipline, applied one level over.
/// How much terminal the chat is given. Thirty was inherited from the board's summary budget,
/// where brevity is the point; a captain asking about a failure needs the error AND what led to
/// it, and a stack trace or a compiler diagnostic is routinely longer than thirty lines.
pub const CHAT_TAIL_LINES: usize = 50;

/// How much of a conversation's delta a reader is given before the gist has to carry it. Bounded
/// for the same reason the tail is: a pane left running all day must not become an unbounded
/// prompt, and a fold is what keeps it from having to.
pub const CONV_DELTA_LINES: usize = 30;

/// The pane's screen RIGHT NOW, asked of the daemon rather than read off a snapshot.
///
/// The chat used to answer from `snapshots/`, which is written by the manager's tick — so "what its
/// screen shows now" was as old as the last tick, and empty whenever the manager was switched off.
/// Asking "what does the terminal say?" and being answered from a file written twenty minutes ago
/// is worse than being told nothing, because the answer is confident and wrong.
///
/// Returns empty if the daemon cannot be reached, so the caller can fall back and SAY it fell back.
pub fn pane_tail_now(session: &str, pane: &str, lines: usize) -> Vec<String> {
    let v = pane_output_of(session, std::slice::from_ref(&pane.to_string()), lines);
    v[pane]["tail"].as_array().into_iter().flatten()
        .filter_map(|l| l.as_str().map(str::to_string))
        .collect()
}

/// Where this session's work actually lives — its first pane's directory.
///
/// Shared on purpose. The chat agent RUNS here, so a path it proposes is relative to this; the
/// bridge then has to resolve that path, and if it uses its own directory instead the path points
/// nowhere and the offer is dropped without a word. Two answers to "where is this session" is the
/// whole bug, so there is one function.
pub fn session_cwd(session: &str) -> Option<PathBuf> {
    existing_session_dir(session)
        .and_then(|d| std::fs::read_to_string(d.join("restore.json")).ok())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["panes"][0]["cwd"].as_str().map(PathBuf::from))
        .filter(|p| p.is_dir())
}

pub fn target_context(kind: &str, id: &str) -> String {
    if kind == "memo" {
        // A memo carries its whole substance in its own file; nothing else to gather.
        for dir in read_all_session_dirs() {
            for e in std::fs::read_dir(dir.join("memos")).into_iter().flatten().flatten() {
                let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
                let Some((front, body)) = split_front(&text) else { continue };
                if front_field(front, "id").as_deref() == Some(id)
                    || e.path().file_stem().map(|s| s.to_string_lossy() == id).unwrap_or(false)
                {
                    return format!("MEMO\n{}", body.trim());
                }
            }
        }
        return String::new();
    }
    // A workspace: its note, then what its pane has actually printed.
    let mut out = String::new();
    for dir in read_all_session_dirs() {
        let note = dir.join("workspaces").join(format!("{id}.md"));
        if let Ok(text) = std::fs::read_to_string(&note) {
            if let Some((_, body)) = split_front(&text) {
                out.push_str(&format!("WHAT THE MANAGER LAST WROTE ABOUT IT\n{}\n\n", body.trim()));
            }
        }
        // The newest snapshot is the only one worth reading — older ones describe a board that
        // has since moved, which is exactly what makes a stale answer sound confident.
        let snaps = dir.join("snapshots");
        let newest = std::fs::read_dir(&snaps).ok().and_then(|rd| {
            let mut f: Vec<PathBuf> = rd.flatten().map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json")).collect();
            f.sort();
            f.pop()
        });
        let Some(newest) = newest else { continue };
        let Ok(v) = std::fs::read_to_string(&newest)
            .ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .ok_or(()) else { continue };
        for w in v["workspaces"].as_array().into_iter().flatten() {
            if w["paneId"].as_str() != Some(id) && w["id"].as_str() != Some(id) {
                continue;
            }
            out.push_str(&format!(
                "STATE\nname: {}\nverdict: {}\nidle for: {}s\n\n",
                w["name"].as_str().unwrap_or("?"),
                w["verdict"].as_str().unwrap_or("?"),
                w["ageSecs"].as_u64().unwrap_or(0),
            ));
            // THE CONVERSATION, when this pane is holding one.
            //
            // A screen is a rendering: fifty lines, reflowed to the phone's width, with everything
            // above the fold gone. The conversation itself is on disk in full, so read that
            // instead — the gist carries what the manager already folded in, the delta carries
            // what has been said since, and both readers see the same pair.
            if let Some(chat) = w["chat"].as_str().filter(|c| !c.is_empty()) {
                // Filed under the DURABLE id, so a gist folded before a reboot is still this
                // conversation's afterwards. Older snapshots carry no `wid`; those fall back to
                // the selector and behave exactly as they did.
                let key = w["wid"].as_str().filter(|s| !s.is_empty()).unwrap_or(id);
                if let Some((gist, delta)) =
                    crate::conv::gist_and_delta(&dir, key, chat, CONV_DELTA_LINES)
                {
                    if !gist.trim().is_empty() {
                        out.push_str(&format!("WHAT THIS CONVERSATION IS ABOUT\n{}\n\n", gist.trim()));
                    }
                    if !delta.trim().is_empty() {
                        out.push_str(&format!("SAID SINCE THEN\n{}\n\n", delta.trim()));
                    }
                }
            }
            // LIVE screen too. The conversation says what was discussed; the screen says what the
            // pane looks like right now — a spinner, a prompt waiting on a [y/N] — which the
            // transcript does not record until it resolves.
            let dir_id = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let live = crate::session::session_name_for_dir(&dir_id)
                .map(|name| pane_tail_now(&name, id, CHAT_TAIL_LINES))
                .unwrap_or_default();
            if !live.is_empty() {
                out.push_str(&format!("WHAT ITS SCREEN SHOWS NOW\n{}\n\n", live.join("\n")));
            } else {
                // Fall back, and SAY it is a fallback. A stale screen presented as the current one
                // is the failure this is guarding against, not the absence of one.
                let tail: Vec<&str> = w["output"]["tail"].as_array().into_iter().flatten()
                    .filter_map(|l| l.as_str()).collect();
                if !tail.is_empty() {
                    let from = tail.len().saturating_sub(CHAT_TAIL_LINES);
                    out.push_str(&format!(
                        "WHAT ITS SCREEN SHOWED AT THE LAST SNAPSHOT (the live pane could not be \
                         read just now — say so rather than implying this is current)\n{}\n\n",
                        tail[from..].join("\n")
                    ));
                }
            }
            let sig = &w["output"]["signals"];
            if sig.is_object() && !sig.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                out.push_str(&format!("EXTRACTED SIGNALS\n{sig}\n\n"));
            }
        }
    }
    out
}

/// Declared intent. `goals.json` and `mission.json` have existed unread this whole time, which is
/// why memo priority has been a guess: importance is relative to a goal, and the agent had none.
pub fn goals_json() -> serde_json::Value {
    let Some(home) = dirs_home() else { return serde_json::Value::Null };
    let read = |n: &str| -> Option<serde_json::Value> {
        serde_json::from_str(&std::fs::read_to_string(home.join(".mars").join(n)).ok()?).ok()
    };
    let mut out = serde_json::Map::new();
    if let Some(g) = read("goals.json") {
        out.insert("goals".into(), g);
    }
    if let Some(m) = read("mission.json") {
        out.insert("mission".into(), m);
    }
    if out.is_empty() { serde_json::Value::Null } else { serde_json::Value::Object(out) }
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}
