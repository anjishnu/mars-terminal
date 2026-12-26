//! What a request typed into Rover can be about: the agents running now, the projects work can start
//! in, and the documents in them. The chat model is shown this list and picks from it; whatever it
//! picks is checked against the same list before it reaches the phone, because the model also reads
//! screens that any program can write on.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}

fn short(s: &str, max: usize) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max { one } else { one.chars().take(max).collect::<String>() + "…" }
}

/// An agent is in front in this row, so words typed there are read by it and not by a shell.
fn has_agent(row: &Value) -> bool {
    !text(row, "chat").is_empty() && !text(row, "cmd").is_empty()
}

/// The list the model answers from. Read when the question is asked, never from a snapshot.
pub fn digest(board: &Value, projects: &[Value], docs: &[Doc]) -> String {
    let mut out = String::from("RUNNING ON THIS MACHINE RIGHT NOW (the number is what `to` takes)\n");
    for r in board["rows"].as_array().into_iter().flatten().filter(|r| text(r, "kind") != "editor") {
        let what = if has_agent(r) { "agent" } else { "terminal, no agent" };
        out.push_str(&format!("[{}] {} — {what}, {}, in {}\n", text(r, "paneId"), text(r, "name"), text(r, "verdict"), text(r, "cwd")));
        let f = &r["facts"];
        for (label, said) in [("about", text(f, "title")), ("last asked", text(f, "ask")), ("now", text(f, "now"))] {
            if !said.is_empty() {
                out.push_str(&format!("    {label}: {}\n", short(said, 240)));
            }
        }
        if let Some(q) = r["blocked"]["prompt"].as_str() {
            out.push_str(&format!("    waiting for an answer to: {}\n", short(q, 240)));
        }
    }
    out.push_str("\nPROJECTS WORK CAN START IN (last used first)\n");
    for p in projects.iter().take(25) {
        out.push_str(&format!("{}\n", text(p, "path")));
    }
    out.push_str("\nNEWEST DOCUMENTS\n");
    for d in docs.iter().take(25) {
        out.push_str(&format!("{} — {}\n", d.path.display(), d.title));
    }
    out
}

/// Check who an offer is for. `None` drops it: a card for something that is not there teaches
/// people that the buttons do nothing.
pub fn ground(mut p: Value, board: &Value, projects: &[Value]) -> Option<Value> {
    let row = |to: &str| {
        let rows = board["rows"].as_array()?;
        let mut named = rows.iter().filter(|r| text(r, "name").eq_ignore_ascii_case(to));
        rows.iter().find(|r| text(r, "paneId") == to).or_else(|| {
            let first = named.next();
            first.filter(|_| named.next().is_none())
        })
    };
    match text(&p, "verb") {
        "tell" => {
            let r = row(text(&p, "to")).filter(|r| has_agent(r))?;
            p["paneId"] = r["paneId"].clone();
            p["to"] = r["name"].clone();
        }
        "rename" if p["to"].is_string() => {
            let r = row(text(&p, "to"))?;
            p["paneId"] = r["paneId"].clone();
            p["to"] = r["name"].clone();
        }
        "start" => {
            let want = text(&p, "project").trim_end_matches('/').to_string();
            let leaf = |v: &Value| Path::new(text(v, "path")).file_name().map(|n| n.to_string_lossy().to_lowercase());
            let mut named = projects.iter().filter(|v| leaf(v) == Some(want.to_lowercase()));
            let found = projects.iter().find(|v| text(v, "path") == want).or_else(|| {
                let first = named.next();
                first.filter(|_| named.next().is_none())
            })?;
            p["project"] = found.clone();
        }
        _ => {}
    }
    Some(p)
}

pub struct Doc {
    pub path: PathBuf,
    pub title: String,
    pub project: String,
    pub at: u64,
}

const SKIP: [&str; 6] = ["node_modules", "target", "dist", "build", "vendor", "venv"];

/// The Markdown files in these projects, newest first. Bounded, since a project can be anything:
/// a few folders deep, and only so many folders each.
pub fn docs(projects: &[Value], keep: usize) -> Vec<Doc> {
    let mut found: Vec<(u64, PathBuf, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for root in projects.iter().map(|p| PathBuf::from(text(p, "path"))) {
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut todo = std::collections::VecDeque::from([(root, 0)]);
        let mut left = crate::tuning::load().docs_folders_max;
        while let Some((dir, depth)) = todo.pop_front().filter(|_| left > 0) {
            left -= 1;
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let file = e.file_name().to_string_lossy().into_owned();
                let Ok(kind) = e.file_type() else { continue };
                if file.starts_with('.') || SKIP.contains(&file.as_str()) {
                    continue;
                }
                if kind.is_dir() && depth < 4 {
                    todo.push_back((e.path(), depth + 1));
                } else if kind.is_file() && file.to_lowercase().ends_with(".md") && seen.insert(e.path()) {
                    let at = e.metadata().ok().and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
                    found.push((at, e.path(), name.clone()));
                }
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.truncate(keep);
    found
        .into_iter()
        .map(|(at, path, project)| Doc { title: title_of(&path), path, project, at })
        .collect()
}

/// Its first heading, or its file name.
fn title_of(path: &Path) -> String {
    use std::io::Read;
    let mut head = Vec::new();
    let _ = std::fs::File::open(path).map(|f| f.take(2048).read_to_end(&mut head));
    String::from_utf8_lossy(&head)
        .lines()
        .find_map(|l| l.strip_prefix("# ").map(|t| short(t, 90)))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
}

pub fn docs_json(docs: &[Doc]) -> Vec<Value> {
    docs.iter().map(|d| json!({ "path": d.path, "title": d.title, "project": d.project, "at": d.at })).collect()
}
