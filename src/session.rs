/// Session daemon: tmux/zellij-style detach/reattach.
///
/// Architecture (recorded in key_design.md §H2): thin client, server renders.
/// The server runs the entire `App` headless and streams ratatui's ANSI bytes
/// over the platform control channel as `Output` frames; the client owns the real TTY,
/// forwards serialized input events, and writes frames verbatim to stdout.
/// One client per session; a new attach takes over. Disconnect leaves the
/// session (buffers, panes, shells, agent threads) running.

use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use crossterm::event::{Event, KeyEvent, MouseEvent};
use ratatui::{
    backend::{Backend, CrosstermBackend, WindowSize},
    buffer::{Buffer, Cell},
    layout::{Position, Rect, Size},
    style::{Color, Style},
    Frame, Terminal, TerminalOptions, Viewport,
};
use serde::{Deserialize, Serialize};

use crate::{
    app::{App, InputEvent},
    ui,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const SESSION_PROTOCOL_VERSION: &str =
    concat!(env!("CARGO_PKG_VERSION"), "/session-2");
pub const RUNTIME_DIR_ENV: &str = "MARS_RUNTIME_DIR";

// ── Protocol ─────────────────────────────────────────────────────────────────

/// A decision settled in conversation, carried into the brief the planner is about to write.
///
/// **This is the field the loop was missing.** `brief.draft` sent a title, so the argument you had
/// just finished evaporated and the planner started from nothing — the disagreement you settled at
/// 11pm came back in three weeks, to a worker with no idea it had ever been settled.
///
/// It lands in `## Decisions already made`, which the brief format already declares BINDING on the
/// worker, and which `parse_made` already reads. No new file, no new state, and the planner
/// receives these as settled rather than re-deriving them.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PriorDecision {
    pub question: String,
    pub chose: String,
    #[serde(default)]
    pub rejected: Option<String>,
    #[serde(default)]
    pub why: String,
}

#[derive(Serialize, Deserialize)]
pub enum ClientFrame {
    Hello {
        cols: u16,
        rows: u16,
        version: String,
        #[serde(default)]
        broker_sock: Option<String>,
        #[serde(default)]
        broker_capability: Option<String>,
    },
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    Resize { cols: u16, rows: u16 },
    /// One-shot query: reply with `Status`, then close (used by `mars ls`).
    Status,
    /// One-shot query: reply with one `Board`, then close. For the alert watch, which must read a
    /// session without counting as somebody looking at it — `Subscribe` marks a phone present.
    Board,
    /// Terminate the session daemon (used by `mars kill <name>`).
    Kill,
    /// Rename the session (used by `mars rename <old> <new>`).
    Rename { to: String },
    /// A person said which conversation this pane shows. On a connection of its own, so a session
    /// too old to know the frame drops that and not the phone's board.
    BindChat { pane: usize, chat: String },
    /// Open a terminal in `cwd` and start Claude there on `task`, in a copy of its own when `copy`.
    /// `id` is the asker's: a second frame with the same one is the same request, sent again
    /// because its first answer was lost. On its own connection, as `BindChat` is.
    StartWork { id: String, cwd: String, task: String, copy: bool },
    /// Open a file as a new tab in the running session (used by a nested
    /// `mars <file>` run from a terminal pane inside this session).
    Open { path: String },
    /// Return the daemon's current broker route to a Mars subprocess running
    /// inside one of its persistent terminal panes.
    BrokerRoute,
    /// Read-only board/briefing subscription (the Rover phone bridge). Unlike
    /// `Hello` this NEVER becomes the owning client — the desktop attach and its
    /// `latest_client_gen` are untouched — it only asks the daemon to start
    /// pushing structured `Board`/`Briefing` frames on the tick cadence. A phone
    /// glancing must not kick the person at the keyboard.
    Subscribe,
    /// Hand a brief to the agent already running in a pane.
    ///
    /// A distinct frame from `PaneInput` because it is the one input that must be REFUSED under a
    /// condition only the daemon can evaluate: whether the process in that pane was started with
    /// the worker tool scope. The bridge cannot check it — it has no pid — and a bridge that
    /// checked a board field and then typed would leave a gap between the two in which the pane
    /// could change. Check and act belong in the same place.
    AssignBrief { pane: usize, brief: String },
    /// Attach a MIRROR: a second render target that never takes the session.
    ///
    /// `Attach` evicts — it sends the previous client `Exit` and hands ownership over, which is
    /// right for "I moved to another terminal" and catastrophic for "I opened a browser tab".
    /// A mirror renders the same frames to another screen and owns nothing: no ownership, no
    /// eviction, no `Exit` to anybody.
    Mirror {
        cols: u16,
        rows: u16,
        /// WHICH SURFACE this mirror is, so the size policy can tell them apart.
        ///
        /// `"desk"` is a browser being worked in and may claim the grid; `"phone"` is a second
        /// pair of eyes and must not — "the target that typed last decides" is right between a
        /// terminal and a desktop browser and a footgun with a phone in it, because answering one
        /// prompt from a pocket would reshape a 211-column session down to 40 and reflow every
        /// full-screen program in it.
        ///
        /// Absent means a client that predates this field. Those are treated as a plain terminal
        /// — the behaviour they were written against — rather than guessed at.
        #[serde(default)]
        surface: Option<String>,
        /// ONE PANE, NOT THE SCREEN. A desk showing one workspace asks for that pane: the session
        /// focuses it, and this mirror receives only its text area — no tab bar, frame or status
        /// line, which the desk already draws in its own chrome. Absent means the whole screen,
        /// which is what every client before this field gets.
        #[serde(default)]
        pane: Option<usize>,
    },
    /// Keystrokes from a mirror, as the bytes a terminal would send.
    ///
    /// A mirror types without owning: no gen, no ownership check, no eviction. That is not a new
    /// privilege — anything that can reach this socket could already `Attach` and take the session
    /// outright — it is the same authority by a path that does not throw anyone off.
    /// A wheel turn from a mirror.
    ///
    /// Separate from `Mouse` for the same reason `MirrorKeys` is separate from `Key`: it carries
    /// no ownership and cannot evict anybody. Separate from `MirrorKeys` because a wheel is not
    /// text — the browser's terminal turns an unhandled wheel into arrow keys, which arrives here
    /// as a burst of Up/Down and moves the selection in MARS. A read gesture with a write effect
    /// is worse than a dead one, which is why the client suppressed the wheel entirely rather
    /// than send that; this is the channel that lets it stop suppressing.
    MirrorWheel {
        /// True for a scroll up.
        up: bool,
        /// Where the pointer was, in cells, so the wheel reaches the pane under it rather than
        /// whichever one happens to be focused.
        col: u16,
        row: u16,
    },
    MirrorKeys {
        data: String,
        /// A monotonic stamp from the client, echoed back on the frame that answers it.
        ///
        /// This is the whole instrument: the client knows when it sent `seq`, the host says which
        /// frame carried its echo, and the difference is keystroke-to-paint measured end to end
        /// rather than estimated from component costs that were never timed.
        #[serde(default)]
        seq: Option<u64>,
    },
    /// Mint an empty brief and set the planner in a pane drafting it. Same argument as
    /// `AssignBrief` for why the daemon does this rather than the bridge: the scope check needs a
    /// pid. The title travels because it is the one thing only the person pressing knows.
    DraftBrief {
        pane: usize,
        title: String,
        /// Defaulted, so a client or daemon that predates this field still speaks the frame.
        #[serde(default)]
        decisions: Vec<PriorDecision>,
    },
    /// Pane-targeted raw input from a Rover subscriber (answering a `[y/N]`) — written
    /// straight to that pane's terminal, WITHOUT taking over the session.
    PaneInput { pane: usize, data: String },
    /// Someone pressed Explain on a pane: ask the model once. The answer rides on its board row.
    Explain { pane: usize },
    /// Start (`Some`) or stop (`None`) streaming a pane's screen to this subscriber —
    /// the phone watching a terminal (e.g. Claude Code) live. `cols`/`rows` are the
    /// viewer's size: while the session is detached, the watched pane is reflowed to fit.
    WatchPane {
        pane: Option<usize>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
        /// Raw-byte streaming (the xterm.js renderer): instead of the ~1 Hz `PaneScreen`
        /// snapshot, seed with the current screen and then stream raw PTY output deltas as
        /// `PaneOutput` frames. Defaults false → the DOM/ANSI snapshot path is unchanged.
        #[serde(default)]
        raw: bool,
    },
    /// The opening line the phone greeted the captain with. The daemon folds it into the next
    /// briefing prompt so the narrative doesn't repeat or contradict it.
    RoverGreeting { text: String },
    /// A raw watcher paging upward: send the last `lines` of that pane's scrollback
    /// (ending with the live screen) so the phone can rebuild its buffer with history.
    PaneHistory { pane: usize, lines: usize },
    /// A window of a pane's transcript, half-open `[from, to)` in line ids. Supersedes
    /// `PaneHistory`: a numbered line means the same thing on both sides of the wire, where
    /// "the last N rows of scrollback" meant something different after every reflow.
    PaneLines { pane: usize, from: u64, to: u64 },
    /// A Rover subscriber asks the daemon to open a NEW terminal tab in this session —
    /// additive (never takes over the desktop client). It appears as a new workspace on the
    /// board and is watchable like any other pane.
    NewTerminal,
    /// Open a terminal AND start a coding agent in it.
    ///
    /// Distinct from `NewTerminal` rather than a flag on it because the two promise different
    /// things: a terminal is ready the moment it exists, while an agent pane is not ready until a
    /// line has been written into a shell that is actually reading. The host owns that wait
    /// (`open_agent_pane`), so no caller can get it wrong by typing the line itself.
    NewAgent,
    /// Rename the WORKSPACE (tab) that owns `pane` — the phone's drawer renaming the workspace
    /// it is standing in. Distinct from `Rename`, which renames the whole session and ends the
    /// connection; this one is additive and the new name returns on the next board push.
    RenameWorkspace { pane: usize, to: String },
}

#[derive(Serialize, Deserialize)]
pub enum ServerFrame {
    /// One rendered frame's ANSI bytes (base64).
    Output { b64: String },
    /// The keystroke stamp this mirror's latest frame answers. Sent immediately BEFORE the frame
    /// it refers to, so a client that reads in order can stamp the arrival without needing the
    /// frame to grow a field every reader would have to skip.
    MirrorAck { seq: u64 },
    /// The size the session is actually being drawn at, sent to a mirror whose own size is not
    /// it. Without this a smaller mirror has no way to know it is seeing the top-left corner of
    /// a bigger screen — the frame it receives is a perfectly valid frame of the wrong grid. With
    /// it, a browser can fit the whole session into its window instead.
    GridSize {
        cols: u16,
        rows: u16,
        /// Whether somebody is attached at the desk, i.e. whether this size is SOMEBODY ELSE'S.
        ///
        /// Without it a mirror cannot tell "the session adopted the size I asked for" from "the
        /// session declined and this is the desk's", and the two want opposite behaviour: the
        /// first means a window resize should propose a new size, the second means it must not.
        /// Guessing by comparing sizes gets it wrong exactly when they coincide.
        #[serde(default)]
        desk: bool,
    },
    /// Raw PTY output of a specific watched pane (base64), for a Rover subscriber running the
    /// xterm.js renderer — the seed frame and the subsequent byte deltas. Carries the pane id
    /// so the phone routes it to the right terminal (unlike `Output`, which is the attach TTY).
    PaneOutput { pane: usize, b64: String },
    /// Reply to `PaneHistory`: scrollback + live screen, with how many history rows are
    /// included and how deep the pane's history actually goes (for a "X of Y" readout).
    PaneHistory { pane: usize, b64: String, lines: usize, total: usize },
    /// Reply to `PaneLines`: one base64 blob per line starting at `from`, plus the retained
    /// floor (`first`) and the id the next line will get (`total`) — enough for an honest
    /// scrollbar and an unambiguous "this is the top".
    PaneLines { pane: usize, from: u64, first: u64, total: u64, rows: Vec<String> },
    /// Connection is over (detach, quit, takeover, refusal) — show `message`.
    Exit { message: String },
    /// Reply to `ClientFrame::Status`.
    /// Reply to `ClientFrame::Status`. `instance_id` is minted ONCE per daemon process and never
    /// re-derived from the name, so it is the stable handle for a session across renames — which
    /// the socket path is not, since the socket is named after the session.
    Status {
        attached: bool,
        version: String,
        #[serde(default)]
        instance_id: String,
        #[serde(default)]
        name: String,
        /// When this daemon started, so a caller can compare it against the mtime of the binary
        /// on disk. `version` cannot answer this — it is CARGO_PKG_VERSION, identical across a
        /// reinstall of the same version over itself, which is the ONLY case that matters here.
        ///
        /// `default` on purpose: a daemon old enough not to send it is, by construction, running
        /// a binary from before this field existed. Zero therefore means "stale" rather than
        /// "unknown", and the absence answers the question it looks like it is failing to answer.
        #[serde(default)]
        started_ts: u64,
    },
    /// Reply to `ClientFrame::BrokerRoute`.
    BrokerRoute {
        session_instance_id: String,
        broker_sock: Option<String>,
        broker_capability: Option<String>,
    },
    /// Pre-serialized workspace-board JSON (the mobile seam's WorkspaceRow[]
    /// plus session + ts). Pushed ONLY to `Subscribe`d clients, so app types
    /// stay out of the protocol and normal attach clients never see it.
    Board { json: String },
    /// Pre-serialized reattach-briefing JSON (the seam's `Briefing`), pushed to
    /// subscribers only while a shift report exists.
    Briefing { json: String },
    /// Pre-serialized `{pane, text}` — the live screen of a watched pane.
    PaneScreen { json: String },
}

pub fn write_frame<T: Serialize>(w: &mut impl Write, frame: &T) -> io::Result<()> {
    let mut line = serde_json::to_string(frame).map_err(io::Error::other)?;
    line.push('\n');
    w.write_all(line.as_bytes())?;
    w.flush()
}

fn send_exit(stream: &crate::sys::control::Stream, message: &str) -> io::Result<()> {
    let mut w = stream.try_clone()?;
    write_frame(&mut w, &ServerFrame::Exit { message: message.to_string() })
}

// ── TTY hygiene ──────────────────────────────────────────────────────────────

/// Repair a TTY left in raw mode by a killed client (SIGKILL can't restore
/// termios, and the next process inherits the mess — `\n` without `\r`,
/// staircase output, no echo). Idempotent; a no-op when stdout isn't a TTY.
/// Also run before entering the TUI, so crossterm saves a *sane* state to
/// restore on exit instead of faithfully re-breaking the terminal.
pub fn sanitize_tty() {
    crate::sys::tty::sanitize();
}

/// On panic, put the terminal back together before the message prints —
/// otherwise the report is unreadable and the shell is left broken.
pub fn install_panic_restore() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        use crossterm::{event, execute, terminal};
        let _ = terminal::disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            terminal::LeaveAlternateScreen,
            event::DisableMouseCapture,
            event::DisableBracketedPaste,
            crossterm::cursor::Show
        );
        sanitize_tty();
        default(info);
    }));
}

// ── Socket paths ─────────────────────────────────────────────────────────────

/// Terminal input bytes → the key events MARS's TUI actually reads.
///
/// A browser hands us what a terminal would send; `apply_input` wants crossterm events. Between
/// them sits this, and it is deliberately small: the chords MARS binds, and nothing speculative.
/// A sequence we do not recognise is DROPPED rather than guessed at — a wrong key in a terminal
/// is not a no-op, it is somebody else's command.
///
/// `C-Space` is `NUL`, not a space with a modifier, which is why mission control would never open
/// from a browser if this only handled the printable range.
pub fn decode_keys(bytes: &[u8]) -> Vec<KeyEvent> {
    use crossterm::event::{KeyCode as K, KeyModifiers as M};
    let mut out = Vec::new();
    let mut i = 0;
    let plain = |c: K| KeyEvent::new(c, M::NONE);
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            // ESC — alone it is Escape; followed by `[` or `O` it is a sequence.
            0x1b => {
                let rest = &bytes[i + 1..];
                let (code, used) = match rest.first() {
                    Some(b'[') | Some(b'O') => match rest.get(1) {
                        Some(b'A') => (Some(K::Up), 3),
                        Some(b'B') => (Some(K::Down), 3),
                        Some(b'C') => (Some(K::Right), 3),
                        Some(b'D') => (Some(K::Left), 3),
                        Some(b'H') => (Some(K::Home), 3),
                        Some(b'F') => (Some(K::End), 3),
                        Some(b'3') if rest.get(2) == Some(&b'~') => (Some(K::Delete), 4),
                        Some(b'5') if rest.get(2) == Some(&b'~') => (Some(K::PageUp), 4),
                        Some(b'6') if rest.get(2) == Some(&b'~') => (Some(K::PageDown), 4),
                        // An unrecognised CSI: skip to its final byte rather than emitting its
                        // digits as if somebody had typed them.
                        _ => {
                            let end = rest.iter().position(|c| c.is_ascii_alphabetic() || *c == b'~');
                            (None, end.map(|e| e + 2).unwrap_or(rest.len() + 1))
                        }
                    },
                    _ => (Some(K::Esc), 1),
                };
                if let Some(c) = code {
                    out.push(plain(c));
                }
                i += used;
            }
            0x00 => { out.push(KeyEvent::new(K::Char(' '), M::CONTROL)); i += 1; } // C-Space
            b'\r' | b'\n' => { out.push(plain(K::Enter)); i += 1; }
            b'\t' => { out.push(plain(K::Tab)); i += 1; }
            0x7f | 0x08 => { out.push(plain(K::Backspace)); i += 1; }
            // C-a … C-z, minus the three above that have their own meaning.
            0x01..=0x1a => {
                let ch = (b'a' + (b - 1)) as char;
                out.push(KeyEvent::new(K::Char(ch), M::CONTROL));
                i += 1;
            }
            _ => {
                // UTF-8, so a pasted em-dash or an accented name arrives intact.
                let len = if b < 0x80 { 1 } else if b >> 5 == 0b110 { 2 } else if b >> 4 == 0b1110 { 3 } else { 4 };
                let end = (i + len).min(bytes.len());
                if let Ok(s) = std::str::from_utf8(&bytes[i..end]) {
                    for c in s.chars() {
                        out.push(plain(K::Char(c)));
                    }
                }
                i = end;
            }
        }
    }
    out
}

/// Mention Rover exactly once, ever, on this machine.
///
/// **Nothing in Mars mentions Rover today.** A person can use Mars for months without learning
/// that their sessions are reachable from a phone, because the only route to that knowledge is a
/// command they have no reason to guess. One line, on the first session this machine ever creates.
///
/// Marked by a file rather than by a counter, because the question is "has this been said" and a
/// count would have to be right about every path that says it. Absent marker → say it; then the
/// marker exists and no path says it again, including this one.
pub fn mention_rover_once() {
    let Some(home) = crate::sys::paths::home_dir() else { return };
    let marker = home.join(".mars").join("rover-mentioned");
    if marker.exists() {
        return;
    }
    if let Some(d) = marker.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    // Written BEFORE printing. If the write fails the line is skipped rather than repeated
    // forever — a hint that reappears every session is an advert, and this gets one chance.
    if std::fs::write(&marker, "shown\n").is_err() {
        return;
    }
    println!(
        "  \x1b[38;5;208mRover\x1b[0m — these sessions are readable from a phone or another browser."
    );
    println!("  Run \x1b[1mmars pair --open\x1b[0m here, or \x1b[1mmars pair\x1b[0m for a phone. Shown once.");
    println!();
}

pub fn socket_dir() -> Result<PathBuf> {
    let base = std::env::var_os(RUNTIME_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("mars-{}", crate::sys::proc::uid_tag()));
    std::fs::create_dir_all(&dir)?;
    crate::sys::fsperm::restrict_dir(&dir)?;
    Ok(dir)
}

pub fn validate_session_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(anyhow!("session name cannot be empty"));
    }
    if name != name.trim() {
        return Err(anyhow!("session name cannot start or end with whitespace"));
    }
    if matches!(name, "." | "..") {
        return Err(anyhow!("session name cannot be a path component"));
    }
    if name.ends_with('.') {
        return Err(anyhow!("session name cannot end with '.'"));
    }
    if name.chars().any(|c| {
        c <= '\u{1f}' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return Err(anyhow!(
            "session name contains a path separator or reserved character"
        ));
    }

    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    let numbered_device = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"));
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered_device
    {
        return Err(anyhow!("session name is reserved by Windows"));
    }
    Ok(())
}

/// `n` bytes of real entropy, hex-encoded.
///
/// Shared by the pairing token and the machine id because both must be unguessable and neither may
/// be derived: the one thing that made the old `$HOSTNAME` identity collide across machines was
/// that it was computed rather than minted.
pub fn mint_hex(n: usize) -> Result<String> {
    use std::io::Read as _;
    let mut buf = vec![0u8; n];
    let mut f = std::fs::File::open("/dev/urandom")
        .map_err(|e| anyhow!("cannot open /dev/urandom: {e}"))?;
    f.read_exact(&mut buf)
        .map_err(|e| anyhow!("short read from /dev/urandom: {e}"))?;
    // A working urandom cannot plausibly return this, but the whole point of this function is that
    // a silent all-zero token once shipped. Cheap to assert, catastrophic to miss.
    if buf.iter().all(|&b| b == 0) {
        return Err(anyhow!("/dev/urandom returned all zeros — refusing to mint a secret"));
    }
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// This machine, durably. Minted once into `~/.mars/machine-id` and never derived again.
///
/// IT WAS `$HOSTNAME`, AND `$HOSTNAME` IS UNSET ON macOS. Measured here: `hostname -s` says
/// `Anjishnus-MacBook-Air` while `$HOSTNAME` is empty, so every Mac fell to the `"lan"` fallback
/// and every session on every Mac minted the byte-identical `lan-<session>`. Two machines each
/// running a session called `mars-dev` were indistinguishable.
///
/// That is not cosmetic, because the client keys on it. `registry.ts` groups paired rows by host —
/// recovered by stripping the `-<session>` suffix — so that one machine's sessions can share one
/// token and one endpoint. With every Mac answering `lan`, that grouping spans MACHINES, and
/// `shareHostToken` then copies the freshest row's token *and endpoint* across the group. One
/// machine's sessions get repointed at another machine's bridge, silently, and it looks like
/// success.
///
/// Not the hostname, not an env var, not the socket path: all three change or vanish, which is
/// exactly how this broke. A minted value is the only kind that cannot.
pub fn machine_id() -> String {
    let Some(dir) = crate::sys::paths::home_dir().map(|h| h.join(".mars")) else {
        return "mars".into();
    };
    let path = dir.join("machine-id");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let t = existing.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    // Real entropy, from the same source the pairing token uses. A pid-and-clock id would be
    // unique enough on one machine and is exactly the kind of thing that collides across two.
    let minted = mint_hex(8)
        .map(|t| format!("m{}", &t[..8.min(t.len())]))
        .unwrap_or_else(|_| "mars".into());
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&path, &minted);
    minted
}

/// A stable-ish daemon identity fingerprint for the prototype (LAN-scoped, TOFU).
/// The real bridge signs with a persistent daemon keypair; credentials pin to THIS.
///
/// Shape preserved deliberately: the client recovers the machine half by stripping the
/// `-<session>` suffix, so changing what the host half IS must not change how it is read.
pub fn daemon_fingerprint(session: &str) -> String {
    format!("{}-{session}", machine_id())
}


pub fn socket_path(name: &str) -> Result<PathBuf> {
    validate_session_name(name)?;
    Ok(socket_dir()?.join(format!("{name}.sock")))
}


/// Ask a live socket who it is: `(name, instance_id, attached)`.
///
/// This is the only way to bind to a session that survives a rename. A socket is named after the
/// session, so `mars rename` moves it; the instance id inside does not move.

/// When this process started, in unix seconds. Recorded once at first call.
pub fn daemon_started_ts() -> u64 {
    use std::sync::OnceLock;
    static STARTED: OnceLock<u64> = OnceLock::new();
    *STARTED.get_or_init(crate::worklog::now_secs)
}

/// Is a daemon that started at `started_ts` running older code than is installed?
///
/// Compares against the mtime of the binary on disk — the same computation the board already
/// sends to the phone, lifted so the CLI can ask it too. A `started_ts` of 0 is a daemon that
/// predates the field, which is itself an answer.
pub fn daemon_is_stale(started_ts: u64) -> bool {
    if started_ts == 0 {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let Ok(m) = std::fs::metadata(&exe) else { return false };
    let Ok(mtime) = m.modified() else { return false };
    let Ok(d) = mtime.duration_since(std::time::UNIX_EPOCH) else { return false };
    d.as_secs() > started_ts
}

/// Every live session on this host, with whether its daemon is behind the installed binary.
pub fn stale_sessions() -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let Ok(dir) = socket_dir() else { return out };
    let Ok(rd) = std::fs::read_dir(&dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("sock") {
            continue;
        }
        if let Some((name, started)) = probe_started(&p) {
            out.push((name, daemon_is_stale(started)));
        }
    }
    out.sort();
    out
}

/// Bring THIS MACHINE onto the binary on disk: `mars upgrade [--yes]`, and a bare `mars reboot`
/// whenever a session is behind.
///
/// `reboot` is a session verb and stays one, but staleness is a property of the HOST: one binary,
/// every daemon. Making the remedy per-session is what let a daemon sit two weeks behind, silently
/// dropping frames it was too old to understand, while every other process on the machine had
/// already been upgraded. So: restart what is stale, leave what is current, and say which is which
/// first.
pub fn upgrade_main(go: bool) -> Result<()> {
    let sessions = stale_sessions();
    if sessions.is_empty() {
        println!("no live sessions on this host.");
        return Ok(());
    }
    let stale: Vec<String> = sessions.iter().filter(|(_, s)| *s).map(|(n, _)| n.clone()).collect();
    for (name, is_stale) in &sessions {
        println!("  {name:<20} {}", if *is_stale { "older code" } else { "current" });
    }
    if stale.is_empty() {
        println!("\nevery session is running the installed binary.");
    } else if !go {
        println!(
            "\n{} session(s) are behind. `mars upgrade --yes` (or a bare `mars reboot`) restarts them.\n\
             Each restores its workspaces; agents resume their exact conversation where one\n\
             was recorded. Check what is running in them first.",
            stale.len()
        );
    } else {
        println!(
            "\n{} session(s) to restart. Each restores its workspaces; agents resume their\n\
             exact conversation where one was recorded, and are named below if not.",
            stale.len()
        );
        let inside = std::env::var("MARS_SESSION").ok();
        for name in restart_order(stale, inside.as_deref()) {
            println!();
            // reboot_main prints the restore plan for this session before acting, which is the
            // part worth reading: it says which agents come back as themselves.
            if let Err(e) = reboot_main(Some(name.clone())) {
                println!("  {name}: {e}");
            }
        }
    }
    // The bridge is not ours to restart: it holds the tunnel, and killing it here would drop every
    // phone to pick up code that an in-place exec can take without dropping anything. It upgrades
    // itself from the phone, or on its own next start.
    println!("\nthe bridge upgrades itself in place — tap `older code · update` on the phone.");
    Ok(())
}

/// The session this command runs inside restarts LAST. Restarting it closes this process's own
/// terminal, and the loop with it — every session after it would be left behind, which is the
/// state the command exists to end.
pub(crate) fn restart_order(mut stale: Vec<String>, inside: Option<&str>) -> Vec<String> {
    if let Some(i) = inside.and_then(|me| stale.iter().position(|n| n == me)) {
        let mine = stale.remove(i);
        stale.push(mine);
    }
    stale
}

/// From a refusal's own words, is the daemon's version older than this binary's? The refusal has
/// named the daemon's version in the same shape since 0.7.0. `None` when it cannot be read, or
/// when the numbers are equal (two builds of one version differ in something else).
pub(crate) fn server_behind(refusal: &str) -> Option<bool> {
    let theirs = refusal.split("server session protocol ").nth(1)?.split(['/', ',']).next()?;
    let parse = |v: &str| {
        v.split('.').map(|p| p.trim().parse::<u64>().ok()).collect::<Option<Vec<u64>>>()
    };
    let (theirs, ours) = (parse(theirs)?, parse(env!("CARGO_PKG_VERSION"))?);
    (theirs != ours).then(|| theirs < ours)
}

/// What to do about an attach refused for a version mismatch. The refusal is worded by the DAEMON,
/// which is the old code when this happens, so no fix to its wording would ever reach the person
/// who needs it; the advice has to come from this side. `behind` is whether the daemon started
/// before the binary on disk was installed (`None` when it could not be asked).
pub(crate) fn mismatch_remedy(name: &str, behind: Option<bool>, exe: &str) -> String {
    let one = format!("mars reboot {name}");
    let w = one.chars().count().max("mars reboot".len()) + 3;
    match behind {
        Some(true) => format!(
            "'{name}' is still running the Mars it started with; the installed one is newer.\n  \
             {one:<w$}restart it on the installed version (workspaces restored, agents resumed)\n  \
             {:<w$}restart every session that is behind",
            "mars reboot"
        ),
        Some(false) => format!(
            "this mars ({exe}) is older than the one running '{name}'.\n  \
             Run the newer copy instead — `which -a mars` lists every one on your PATH."
        ),
        None => format!(
            "  {one:<w$}restart it on the installed version\n  \
             If this mars ({exe}) is the older one, run the newer copy instead: which -a mars"
        ),
    }
}

/// Ask one daemon its name and start time.
fn probe_started(path: &std::path::Path) -> Option<(String, u64)> {
    let stream = crate::sys::control::connect(path).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(2500))).ok()?;
    let mut w = stream.try_clone().ok()?;
    write_frame(&mut w, &ClientFrame::Status).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(stream).read_line(&mut line).ok()?;
    match serde_json::from_str::<ServerFrame>(line.trim()).ok()? {
        ServerFrame::Status { name, started_ts, .. } => {
            let name = if name.is_empty() {
                path.file_stem()?.to_str()?.to_string()
            } else {
                name
            };
            Some((name, started_ts))
        }
        _ => None,
    }
}

pub fn identify(path: &std::path::Path) -> Option<(String, String, bool)> {
    // More patient than `query_attached`'s 500ms: this is called by a bridge re-resolving its
    // target, sometimes moments after a rename, against a daemon that is also serving an attached
    // client and a phone. Giving up on one slow reply would look exactly like "the session is
    // gone" and drop a live connection.
    let stream = crate::sys::control::connect(path).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(2500))).ok()?;
    let mut w = stream.try_clone().ok()?;
    write_frame(&mut w, &ClientFrame::Status).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(stream).read_line(&mut line).ok()?;
    match serde_json::from_str::<ServerFrame>(line.trim()).ok()? {
        ServerFrame::Status { attached, instance_id, name, .. } => {
            let name = if name.is_empty() {
                path.file_stem()?.to_str()?.to_string()
            } else {
                name
            };
            Some((name, instance_id, attached))
        }
        _ => None,
    }
}

/// Every session socket on this machine, with the session's name.
#[cfg(feature = "web")]
pub fn live_sockets() -> Vec<(String, PathBuf)> {
    let Some(rd) = socket_dir().ok().and_then(|d| std::fs::read_dir(d).ok()) else { return Vec::new() };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "sock"))
        .filter_map(|p| Some((p.file_stem()?.to_str()?.to_string(), p)))
        .collect()
}

/// A session's board, read once without subscribing. `None` from a session that is gone, or was
/// started by a Mars that does not know the question.
#[cfg(feature = "web")]
pub fn board_once(path: &std::path::Path) -> Option<String> {
    let stream = crate::sys::control::connect(path).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(2500))).ok()?;
    let mut w = stream.try_clone().ok()?;
    write_frame(&mut w, &ClientFrame::Board).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(stream).read_line(&mut line).ok()?;
    match serde_json::from_str::<ServerFrame>(line.trim()).ok()? {
        ServerFrame::Board { json } => Some(json),
        _ => None,
    }
}

/// Find the live session with this instance id, wherever it has been renamed to.
/// Returns `(current_name, socket_path)`.
pub fn socket_for_instance(instance_id: &str) -> Option<(String, PathBuf)> {
    if instance_id.is_empty() {
        return None;
    }
    let dir = socket_dir().ok()?;
    // Two passes: a rename moves the socket file while the daemon keeps serving the same inode,
    // and the first probe can land inside that window.
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(150));
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("sock") {
                continue;
            }
            if let Some((name, id, _)) = identify(&p) {
                if id == instance_id {
                    return Some((name, p));
                }
            }
        }
    }
    None
}

/// The socket for the session a phone asked for: `(socket, its new name if it was renamed)`.
///
/// THE INSTANCE FIRST. A name is reused — Mars calls a new session "0" once the old "0" is renamed
/// — and an instance id never is, so a link that carries one reaches the session it was made for:
/// asking by name first handed a phone paired to the old "0" the new one's board, and its keys.
/// Renamed is not gone either: the client is told the new name so its next link is current.
/// Then the name, and then the directory's birth name (a session renamed at the desk keeps it,
/// and it is the name the phone paired under). An instance id that no longer answers is a session
/// started again, after a reboot or a crash, under the name it had: the name finds it.
pub fn resolve_wanted(name: &str, instance: Option<&str>) -> Option<(PathBuf, Option<String>)> {
    if let Some((now, p)) = socket_for_instance(instance.unwrap_or("")) {
        return Some((p, (now != name).then_some(now)));
    }
    socket_path(name)
        .ok()
        .filter(|p| identify(p).is_some())
        .or_else(|| socket_for_session_dir(name).map(|(_, p)| p))
        .map(|p| (p, None))
}

/// Find the socket now serving this SESSION, whatever process is behind it.
/// Returns `(current_name, socket_path)`.
///
/// The distinction from `socket_for_instance` is the whole point, and it is subtle enough to have
/// shipped wrong. An `instance_id` is `pid-nanos`, minted afresh every time a daemon starts — it
/// is immutable, but it is not DURABLE. It names a process, and the process is precisely the thing
/// a reboot replaces. A bridge holding one across a restart finds nothing and refuses every
/// connection from then on, which is a locked-out phone rather than a visible error.
///
/// A session outlives its daemons, and what carries that identity is its DIRECTORY under
/// `~/.mars/sessions/`. The directory name is fixed at creation; a rename rewrites the `name`
/// field inside `meta.json` and leaves the directory alone. So: directory → current name →
/// socket, re-read on every call so a rename is followed rather than cached.
/// The name this session directory currently goes by.
///
/// Split out from the socket lookup so the property that matters is testable without a live
/// daemon: the answer depends on the directory and the CURRENT name, and on nothing about the
/// process. Feeding it a directory whose `instance_id` has changed must change nothing.
pub fn session_name_for_dir(dir_id: &str) -> Option<String> {
    if dir_id.is_empty() {
        return None;
    }
    let sdir = crate::manager::sessions_root()?.join(dir_id);
    let meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(sdir.join("meta.json")).ok()?).ok()?;
    meta["name"].as_str().filter(|n| !n.is_empty()).map(String::from)
}

pub fn socket_for_session_dir(dir_id: &str) -> Option<(String, PathBuf)> {
    // Re-read per call, so a rename between two connections is followed rather than cached.
    let name = session_name_for_dir(dir_id)?;
    let path = socket_path(&name).ok()?;
    // Probe rather than trust the file's existence: a socket left behind by a dead daemon is
    // exactly what "the session is gone" is supposed to catch, and `identify` already answers it.
    let (live_name, _, _) = identify(&path)?;
    Some((live_name, path))
}

/// The session a bridge should serve when told nothing: the one a client is ATTACHED to.
///
/// Defaulting to "the first session listed" is how a bridge ended up serving a name whose daemon
/// had no socket, then quietly forwarding an empty board forever — a failure that looks exactly
/// like a broken phone app.
pub fn attached_session() -> Option<String> {
    let live: Vec<(String, bool, bool)> = list_sessions().ok()?;
    live.iter()
        .find(|(_, alive, attached)| *alive && *attached)
        .or_else(|| live.iter().find(|(_, alive, _)| *alive))
        .map(|(n, _, _)| n.clone())
}

/// Ask a live session whether a client is currently attached.
fn query_attached(path: &std::path::Path) -> Option<bool> {
    let stream = crate::sys::control::connect(path).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
    let mut w = stream.try_clone().ok()?;
    write_frame(&mut w, &ClientFrame::Status).ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    match serde_json::from_str::<ServerFrame>(line.trim()).ok()? {
        ServerFrame::Status { attached, .. } => Some(attached),
        _ => None,
    }
}

#[cfg(feature = "ssh")]
fn query_broker_route_at(
    path: &std::path::Path,
) -> Result<(Option<String>, Option<String>, String)> {
    let stream = crate::sys::control::connect(&path)
        .map_err(|_| anyhow!("parent session control endpoint is unavailable"))?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut w = stream.try_clone()?;
    write_frame(&mut w, &ClientFrame::BrokerRoute)?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    match serde_json::from_str::<ServerFrame>(line.trim())? {
        ServerFrame::BrokerRoute {
            session_instance_id,
            broker_sock,
            broker_capability,
        } => Ok((broker_sock, broker_capability, session_instance_id)),
        ServerFrame::Exit { message } => Err(anyhow!(message)),
        _ => Err(anyhow!("parent session returned an invalid broker route")),
    }
}

#[cfg(feature = "ssh")]
pub(crate) fn query_broker_route(
    name: &str,
    expected_instance_id: Option<&str>,
) -> Result<(Option<String>, Option<String>, String)> {
    let preferred = socket_path(name)?;
    if let Ok(route) = query_broker_route_at(&preferred) {
        if expected_instance_id.is_none_or(|expected| route.2 == expected) {
            return Ok(route);
        }
    }
    let Some(expected) = expected_instance_id else {
        return Err(anyhow!("no live parent session '{name}'"));
    };
    for entry in std::fs::read_dir(socket_dir()?)?.flatten() {
        let path = entry.path();
        if path == preferred || path.extension().and_then(|value| value.to_str()) != Some("sock") {
            continue;
        }
        if let Ok(route) = query_broker_route_at(&path) {
            if route.2 == expected {
                return Ok(route);
            }
        }
    }
    Err(anyhow!("no live parent session instance '{expected}'"))
}

// A bare `mars` names its session explorer · action-or-direction · place: `probe-finds-ice`,
// `tug-into-orbit`. Every machine used to call its first session `0`, so two machines' sessions
// were indistinguishable at a glance; three words you can picture are not. The first word is the
// handle — no two sessions on a machine share it while the list lasts, so `mars attach probe`, or
// `mars attach p`, finds one. Within each list no two words share their first two letters, so two
// typed letters always settle a word. Screened out: space-mission and programme names, Mars place
// names, developer-tool names, negative words, and "mars"/"rover".
const STORY_WHO: &[&str] = &[
    "probe", "lander", "scout", "drone", "pilot", "comet", "beacon", "glider", "skiff", "rambler",
    "seeker", "nimbus", "tug", "mapper", "petrel", "plume", "egret", "herald", "tracer", "walker",
    "hauler", "miner", "diver", "ferry", "orbiter", "shuttle", "capsule", "kestrel", "crawler",
    "cutter", "sailor", "robin", "wind", "cloud", "wren", "owl", "finch", "spark", "jumper",
    "vessel", "gull", "hopper", "barge", "echo", "tender", "ion", "meteor", "signal", "dove", "gyro",
];
const STORY_MOVE: &[&str] = &[
    // what it does …
    "finds", "climbs", "maps", "hears", "watches", "crosses", "reaches", "circles", "charts",
    "follows", "greets", "tracks", "spots", "orbits", "rides", "scales", "drills", "lights",
    "samples", "skims", "roams", "seeks", "digs", "lands", "surveys", "visits", "hails", "braves",
    "outruns", "images", "logs", "jumps", "pings", "names",
    // … or which way it is going
    "over", "past", "under", "beyond", "across", "above", "along", "near", "around", "toward",
    "through", "into", "onto", "amid", "atop", "within",
];
const STORY_WHERE: &[&str] = &[
    "ice", "ridge", "dune", "dawn", "frost", "moon", "canyon", "crater", "aurora", "geyser",
    "storm", "basin", "water", "spire", "vent", "mesa", "glacier", "horizon", "valley", "tundra",
    "nebula", "haze", "summit", "pole", "chasm", "cliff", "gorge", "shore", "lake", "plain",
    "outpost", "fjord", "north", "orbit", "oasis", "tide", "mist", "equator", "zenith", "bluff",
    "inlet", "upland", "earth", "ravine", "trench", "alcove", "flume", "pass", "sky", "yardang",
];

/// The name a bare `mars` gives its session: three story words whose first word, and if possible
/// whose first letter, no session on this machine already starts with.
pub fn next_auto_name() -> Result<String> {
    let taken: Vec<String> = list_sessions()?.into_iter().map(|(n, _, _)| n).collect();
    Ok(story_name(&taken, random_u64))
}

/// Not a secret, just unpredictable: std seeds every `RandomState` from the OS, so no dependency.
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    h.finish()
}

pub(crate) fn story_name(taken: &[String], mut rand: impl FnMut() -> u64) -> String {
    let mut pick = |xs: &[&'static str]| xs[(rand() % xs.len() as u64) as usize];
    let heads: Vec<&str> = taken.iter().map(|n| n.split('-').next().unwrap_or("")).collect();
    let fresh: Vec<&str> = STORY_WHO.iter().copied().filter(|w| !heads.contains(w)).collect();
    let fresh_letter: Vec<&str> =
        fresh.iter().copied().filter(|w| !heads.iter().any(|h| h.starts_with(&w[..1]))).collect();
    let who = if !fresh_letter.is_empty() {
        pick(&fresh_letter)
    } else if !fresh.is_empty() {
        pick(&fresh)
    } else {
        pick(STORY_WHO) // fifty sessions in: the handle repeats, the whole name still must not
    };
    for _ in 0..1000 {
        let name = format!("{who}-{}-{}", pick(STORY_MOVE), pick(STORY_WHERE));
        if !taken.contains(&name) {
            return name;
        }
    }
    // 2,500 endings for one handle, all taken: the old numbering still works.
    (0..).map(|n| n.to_string()).find(|n| !taken.contains(n)).unwrap_or_else(|| "0".into())
}

/// Still wearing the name Mars gave it — a number from before story names, or three story words —
/// so an AI-suggested name may be offered. A name the user chose is never second-guessed.
pub fn is_default_name(name: &str) -> bool {
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    let mut w = name.split('-');
    matches!(
        (w.next(), w.next(), w.next(), w.next()),
        (Some(a), Some(b), Some(c), None)
            if STORY_WHO.contains(&a) && STORY_MOVE.contains(&b) && STORY_WHERE.contains(&c)
    )
}

/// `mars attach <name>`: the session of that name, else the one live session whose name starts
/// with it — the first word, or its first letters.
pub(crate) fn attach_target(name: &str, live: &[String]) -> String {
    if live.iter().any(|n| n == name) {
        return name.to_string();
    }
    let mut hits = live.iter().filter(|n| n.starts_with(name));
    match (hits.next(), hits.next()) {
        (Some(only), None) => only.clone(),
        _ => name.to_string(),
    }
}

/// (name, alive, attached) for every session socket, oldest session first; stale sockets are
/// removed.
///
/// Oldest first, not by name. Sorted by name, every new auto-numbered session (`0`, `1`, …) landed
/// above the named ones, and `10` above `2`, so the list reshuffled each time one was made.
pub fn list_sessions() -> Result<Vec<(String, bool, bool)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(socket_dir()?)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("sock") {
            continue;
        }
        let name = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
        // A session from before birth records were kept falls back to its socket's age.
        let made = session_born(&name)
            .or_else(|| {
                let t = std::fs::symlink_metadata(&path).and_then(|m| m.modified()).ok()?;
                Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
            })
            .unwrap_or(u64::MAX);
        match query_attached(&path) {
            Some(attached) => out.push((made, name, true, attached)),
            None => match crate::sys::control::probe(&path) {
                crate::sys::control::Probe::Dead => {
                    let _ = std::fs::remove_file(&path);
                    forget_born(&name);
                    out.push((made, name, false, false));
                }
                crate::sys::control::Probe::Live
                | crate::sys::control::Probe::Indeterminate => {
                    out.push((made, name, true, false));
                }
            },
        }
    }
    out.sort();
    Ok(out.into_iter().map(|(_, name, alive, attached)| (name, alive, attached)).collect())
}

/// When a session was made, kept beside its socket. Not the socket's own timestamp: a reboot
/// recreates the socket, and that would send a rebooted session to the bottom of `mars ls`.
fn born_path(name: &str) -> Result<PathBuf> {
    Ok(socket_path(name)?.with_extension("born"))
}

pub fn session_born(name: &str) -> Option<u64> {
    std::fs::read_to_string(born_path(name).ok()?).ok()?.trim().parse().ok()
}

pub fn set_session_born(name: &str, ts: u64) {
    if let Ok(p) = born_path(name) {
        let _ = std::fs::write(p, ts.to_string());
    }
}

fn forget_born(name: &str) {
    if let Ok(p) = born_path(name) {
        let _ = std::fs::remove_file(p);
    }
}

// ── Server ───────────────────────────────────────────────────────────────────

/// Render sink: buffers ratatui's ANSI writes, ships one Output frame per
/// flush (i.e. per drawn frame). A write failure marks the target dead, and the NEXT draw is
/// the one that fails.
///
/// Failing the next draw rather than the current one keeps the frame that discovered the death
/// intact, and it is what lets `mirrors.retain_mut` actually retain. Before this, `flush`
/// swallowed the error and returned `Ok`, so a mirror whose browser tab had closed stayed in the
/// vector forever, drawn to on every frame — and once the session's size came to depend on which
/// mirrors are attached, a ghost could decide it.
struct FrameWriter {
    stream: crate::sys::control::Stream,
    buf: Vec<u8>,
    dead: bool,
    /// Set around a mirror's draw: flushes wait for the end of it. Shared, because ratatui 0.29
    /// keeps its backend's writer behind an unstable accessor.
    hold: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl FrameWriter {
    fn new(stream: crate::sys::control::Stream) -> Self {
        // Don't let one wedged client stall the whole session forever.
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        FrameWriter { stream, buf: Vec::new(), dead: false, hold: Default::default() }
    }
}

/// Draw one mirror frame as ONE `Output`, painted whole.
///
/// ratatui flushes mid-draw — showing the cursor and moving it are each flushed on their own — so
/// a draw left as two or three frames, and a browser could paint between them: the cursor at the
/// end of the last cell written, then back where it belongs. The synchronized-update markers
/// (DEC 2026) also stop a terminal painting a large frame it has only partly parsed. A terminal
/// that does not know them ignores them.
fn draw_whole(
    term: &mut Terminal<CrosstermBackend<FrameWriter>>,
    hold: &std::sync::atomic::AtomicBool,
    draw: impl FnOnce(&mut ratatui::Frame),
) -> io::Result<()> {
    use std::sync::atomic::Ordering;
    hold.store(true, Ordering::SeqCst);
    let drawn = term.backend_mut().write_all(b"\x1b[?2026h").and_then(|_| term.draw(draw).map(|_| ()));
    let closed = term.backend_mut().write_all(b"\x1b[?2026l");
    hold.store(false, Ordering::SeqCst);
    drawn?;
    closed?;
    Write::flush(term.backend_mut())
}

impl Write for FrameWriter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if self.dead {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "render target gone"));
        }
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        if self.hold.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        if self.buf.is_empty() || self.dead {
            self.buf.clear();
            return Ok(());
        }
        let frame = ServerFrame::Output { b64: B64.encode(&self.buf) };
        self.buf.clear();
        if write_frame(&mut self.stream, &frame).is_err() {
            self.dead = true;
        }
        Ok(())
    }
}

enum SrvEvent {
    Attach {
        stream: crate::sys::control::Stream,
        cols: u16,
        rows: u16,
        gen: u64,
        broker_sock: Option<String>,
        broker_capability: Option<String>,
    },
    Input {
        event: InputEvent,
        gen: u64,
    },
    ClientGone(u64),
    /// `mars kill <name>` — force-quit (autosaves first, skips the dirty guard).
    Kill,
    /// `mars rename <old> <new>`.
    Rename(String),
    /// A nested `mars <file>` — open it as a new tab here.
    OpenFile(String),
    /// Hand a brief to the agent in a pane — refused unless that agent carries the worker scope.
    BindChat { pane: usize, chat: String },
    StartWork { id: String, cwd: String, task: String, copy: bool },
    AssignBrief { pane: usize, brief: String },
    /// Mint a brief and set a planner drafting it — refused unless that agent carries the planner
    /// scope.
    DraftBrief {
        pane: usize,
        title: String,
        decisions: Vec<PriorDecision>,
    },
    /// A second render target joined. Carries its own stream and size: one `Terminal` has one
    /// `Viewport::Fixed`, so a browser and a phone at different sizes cannot share one.
    Mirror { stream: crate::sys::control::Stream, cols: u16, rows: u16, id: u64, surface: Option<String>, pane: Option<usize> },
    MirrorKeys { data: String, id: u64, seq: Option<u64> },
    MirrorWheel { up: bool, col: u16, row: u16, id: u64 },
    /// A read-only mobile subscriber joined: start pushing board/briefing frames
    /// to this stream. Does NOT touch client ownership (non-takeover glance).
    Subscribe { stream: crate::sys::control::Stream },
    Board { stream: crate::sys::control::Stream },
    Explain { pane: usize },
    /// A subscriber wrote raw input to a pane (the phone answering a prompt).
    PaneInput { pane: usize, data: String },
    /// A subscriber wants to watch (or stop watching) a pane's screen, at their size.
    /// `raw` selects the xterm.js byte-stream path over the ANSI-snapshot path.
    /// `conn` names the subscriber, so only whoever holds the pane's size can give it up.
    WatchPane { pane: Option<usize>, cols: Option<u16>, rows: Option<u16>, raw: bool, conn: u64 },
    /// A subscriber asked to open a new terminal tab (the phone's "New terminal").
    NewTerminal,
    /// Open a terminal and start a coding agent in it. See `ClientFrame::NewAgent`.
    NewAgent,
    /// A subscriber renamed the workspace owning this pane (the phone's drawer).
    RenameWorkspace { pane: usize, to: String },
    /// A subscriber asked for a pane's scrollback (paging up in the xterm.js renderer).
    PaneHistory { pane: usize, lines: usize },
    /// A subscriber asked for a window of a pane's transcript, by line id.
    PaneLines { pane: usize, from: u64, to: u64 },
    /// The phone reported the greeting it opened with (briefing continuity).
    RoverGreeting(String),
}

/// Push the current structured board (and briefing, when one exists) to every
/// mobile subscriber, dropping any whose socket has closed. Inert with no
/// subscribers — the JSON is never built unless a phone is listening.
fn push_mobile(app: &mut App, subs: &mut Vec<crate::sys::control::Stream>) {
    if subs.is_empty() {
        return;
    }
    // Sample host health so the phone's ambient stats stay live even while the session
    // is detached (the render loop that normally samples isn't running headless). GPU is
    // included — valuable during training; self-trims to nothing when nvidia-smi is absent.
    app.health.maybe_sample(std::path::Path::new("."), true);
    let board = app.mobile_board_json();
    let briefing = app.mobile_briefing_json();
    subs.retain_mut(|s| {
        if write_frame(s, &ServerFrame::Board { json: board.clone() }).is_err() {
            return false;
        }
        if let Some(b) = &briefing {
            if write_frame(s, &ServerFrame::Briefing { json: b.clone() }).is_err() {
                return false;
            }
        }
        true
    });
}

struct BrokerRouteReset;

impl Drop for BrokerRouteReset {
    fn drop(&mut self) {
        crate::broker::reset_session_broker();
    }
}

fn make_terminal(
    stream: crate::sys::control::Stream,
    cols: u16,
    rows: u16,
) -> Result<Terminal<CrosstermBackend<FrameWriter>>> {
    make_terminal_on(FrameWriter::new(stream), cols, rows)
}

fn make_terminal_on(writer: FrameWriter, cols: u16, rows: u16) -> Result<Terminal<CrosstermBackend<FrameWriter>>> {
    let backend = CrosstermBackend::new(writer);
    // Fixed viewport: the daemon has no TTY to query for a size.
    let term = Terminal::with_options(
        backend,
        TerminalOptions { viewport: Viewport::Fixed(Rect::new(0, 0, cols, rows)) },
    )?;
    Ok(term)
}

// ── The session grid: one size, one render, many targets ─────────────────────
//
// `ui::render` is not a pure read of the App. It WRITES the size of every pane's PTY (`ui.rs`,
// "Keep terminal PTYs sized to their panes' inner area"), because for four years there was one
// render target and "the size I am drawing at" and "the size the session is" were the same fact.
//
// A mirror made them two facts. Rendering the same App into two `Viewport::Fixed` terminals of
// different sizes did not draw two pictures — it resized the session twice per frame, in opposite
// directions, forever. A shell prompt shrugs that off by redrawing one line. A full-screen TUI
// does not: it re-lays-out on every SIGWINCH and emits differential updates against a width that
// has already changed underneath it, which is why the Claude Code panes turned to confetti while
// the bash panes only looked slightly wrong.
//
// The fix is tmux's arrangement, and it is older than this bug by twenty years: the SESSION has a
// size. It renders itself once, into a grid that belongs to no target. Everyone watching is a
// viewport onto that grid — they copy from it, and copying cannot resize anything.

/// A ratatui backend that is nothing but a grid in memory.
///
/// This is the session's own screen. It has no socket, no TTY and no viewer, which is the point:
/// it can be the one authoritative size without that size being some particular watcher's.
struct GridBackend {
    buf: Buffer,
    cursor: Position,
    cursor_visible: bool,
}

impl GridBackend {
    fn new(cols: u16, rows: u16) -> Self {
        GridBackend {
            buf: Buffer::empty(Rect::new(0, 0, cols, rows)),
            cursor: Position::ORIGIN,
            cursor_visible: false,
        }
    }

    /// Where a viewer should put its cursor, or `None` when the frame hid it.
    fn cursor(&self) -> Option<Position> {
        self.cursor_visible.then_some(self.cursor)
    }
}

impl Backend for GridBackend {
    /// ratatui hands over only the cells that CHANGED since the last frame, so this buffer has to
    /// persist between draws — it is the accumulated screen, exactly as a real terminal's is.
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        for (x, y, cell) in content {
            if let Some(dst) = self.buf.cell_mut(Position::new(x, y)) {
                *dst = cell.clone();
            }
        }
        Ok(())
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = false;
        Ok(())
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = true;
        Ok(())
    }
    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor)
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.cursor = position.into();
        Ok(())
    }
    fn clear(&mut self) -> io::Result<()> {
        self.buf.reset();
        Ok(())
    }
    fn size(&self) -> io::Result<Size> {
        Ok(self.buf.area.as_size())
    }
    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize { columns_rows: self.buf.area.as_size(), pixels: Size::default() })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn make_grid(cols: u16, rows: u16) -> Result<Terminal<GridBackend>> {
    let term = Terminal::with_options(
        GridBackend::new(cols, rows),
        TerminalOptions { viewport: Viewport::Fixed(Rect::new(0, 0, cols, rows)) },
    )?;
    Ok(term)
}

/// Which render target most recently received a keystroke.
///
/// THE POINT IS INPUT, NOT ATTACHMENT. Opening a browser tab still moves nothing — that property
/// is selfchecked and it is why the mirror exists. But a session has one PTY and therefore one
/// size, and when the person is demonstrably working in a target, that target is the one whose
/// shape the programs inside should be laid out for. tmux calls this `window-size latest` and has
/// lived with it for twenty years.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LastInput {
    Owner,
    Mirror(u64),
}

/// Mirror identities. A vector index is a derived id — it changes when an earlier mirror is
/// pruned — so the target that was typed into would silently become a different one.
static MIRROR_IDS: AtomicU64 = AtomicU64::new(1);
static SUBSCRIBER_IDS: AtomicU64 = AtomicU64::new(1);

/// A second render target. Owns nothing — not the session, and not its size.
struct MirrorTarget {
    /// Which surface this mirror is — see `ClientFrame::Mirror::surface`. `None` for a client
    /// older than the field, which is treated as a plain terminal.
    surface: Option<String>,
    /// The pane this mirror shows alone — see `ClientFrame::Mirror::pane`.
    pane: Option<usize>,
    id: u64,
    term: Terminal<CrosstermBackend<FrameWriter>>,
    /// The writer's hold flag — see `draw_whole`.
    hold: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// A private handle on the same socket, for the frames that are not rendered bytes.
    sock: crate::sys::control::Stream,
    cols: u16,
    rows: u16,
    /// The grid size last announced to this mirror, so an unchanged size is not re-sent every
    /// frame. `None` until the first announcement, which is therefore always made.
    announced: Option<(u16, u16)>,
    /// A keystroke stamp waiting for the frame that answers it. See `ServerFrame::MirrorAck`.
    pending_ack: Option<u64>,
}

/// The one size the session draws itself at.
///
/// THE TARGET YOU ARE TYPING IN DECIDES. A session has one PTY and therefore one size, so this is
/// a choice about whose shape the programs inside are laid out for, and the honest answer is
/// "whoever is actually working".
///
/// It was the owner unconditionally, and that is wrong in a way that only shows up at real sizes.
/// A desk terminal 239 columns wide, mirrored into a 980px browser column, has to be scaled to a
/// 3.6px cell to fit — illegible — and because the fit is by the binding axis it leaves half the
/// height empty. The desk client that pins it is usually an idle window nobody is sitting at. So
/// the rule that protected the person at the keyboard was, most of the time, protecting nobody
/// and ruining the surface actually in use.
///
/// OPENING A TAB STILL MOVES NOTHING. The trigger is a keystroke, not an attach, so the property
/// the mirror exists for survives: a browser that is watching takes nothing, and the selfcheck
/// that asserts it still passes. What changes is that a browser being TYPED IN stops being
/// letterboxed into unreadability.
///
/// `MARS_GRID_SIZE=owner` restores the old rule for anyone who wants the desk to be immovable —
/// tmux's `manual` in spirit. Anything else, including unset, is `latest`.
fn grid_size(
    client: Option<(u16, u16)>,
    mirrors: &[MirrorTarget],
    last: Option<LastInput>,
    chrome: (u16, u16),
) -> Option<(u16, u16)> {
    // A pane-only mirror asks for its PANE to be its size, so the session is drawn that much
    // larger: the frame, tab bar and status line around the pane are cropped away, not squeezed in.
    let want = |m: &MirrorTarget| match m.pane {
        Some(_) => (m.cols.saturating_add(chrome.0), m.rows.saturating_add(chrome.1)),
        None => (m.cols, m.rows),
    };
    let fallback = || client.or_else(|| mirrors.last().map(want));
    if std::env::var("MARS_GRID_SIZE").as_deref() == Ok("owner") {
        return fallback();
    }
    match last {
        // The mirror that was typed into, if it is still attached AND is a surface allowed to
        // claim the grid. A mirror that has since gone decides nothing — falling back is not a
        // lost preference, it is the absence of a target.
        //
        // NOT EVERY SURFACE MAY RESHAPE THE SESSION. "The target typed into last decides" is
        // right between a terminal and a desktop browser, which are comparable screens, and a
        // footgun with a phone in it: answering one `[y/N]` from a pocket would drag a
        // 211-column session down to 40 and reflow every full-screen program running in it. A
        // phone is a second pair of eyes and one thumb, not a new window size.
        //
        // `None` — a client older than the field — keeps the old behaviour rather than being
        // guessed at, because that is what it was written against.
        Some(LastInput::Mirror(id)) => mirrors
            .iter()
            .find(|m| m.id == id)
            .filter(|m| m.surface.as_deref() != Some("phone"))
            .map(want)
            .or_else(fallback),
        Some(LastInput::Owner) | None => fallback(),
    }
}

/// Copy the session grid onto one target: crop what does not fit, pad what is left over.
///
/// The pad is tmux's `·`, and it is deliberately visible. A target that is not the session's size
/// should look unmistakably like one, because the alternative — blank space that could equally be
/// the app's own background — is a rendering bug you cannot tell from a design.
fn blit(frame: &mut Frame, src: &Buffer, cursor: Option<Position>) {
    blit_from(frame, src, cursor, Position::new(0, 0), None)
}

/// `blit`, reading the source from `origin` and no further than `limit` — the pane-only crop.
/// Cells past the pane are padded like any other shortfall, and a cursor outside the pane is left
/// unplaced rather than drawn somewhere it is not.
fn blit_from(
    frame: &mut Frame,
    src: &Buffer,
    cursor: Option<Position>,
    origin: Position,
    limit: Option<Rect>,
) {
    let area = frame.area();
    let mut pad = Cell::new("·");
    pad.set_style(Style::new().fg(Color::DarkGray));
    let dst = frame.buffer_mut();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let at = Position::new(x, y);
            let from = Position::new(x.saturating_add(origin.x), y.saturating_add(origin.y));
            let inside = limit.is_none_or(|l| l.contains(from));
            let Some(cell) = dst.cell_mut(at) else { continue };
            *cell = match src.cell(from).filter(|_| inside) {
                Some(s) => s.clone(),
                None => pad.clone(),
            };
        }
    }
    // A cropped-away cursor is left unplaced rather than clamped to the edge: a cursor sitting
    // somewhere it is not is worse than no cursor at all.
    if let Some(p) = cursor {
        let inside = limit.is_none_or(|l| l.contains(p));
        if inside && p.x >= origin.x && p.y >= origin.y {
            let q = Position::new(p.x - origin.x, p.y - origin.y);
            if area.contains(q) {
                frame.set_cursor_position(q);
            }
        }
    }
}

/// The daemon: owns the App, keeps running with or without a client.
/// `name`/`path` are mutable: live rename moves the socket file (the bound
/// listener follows the inode, so clients keep connecting — verified).
/// How long after a keystroke the loop polls tightly for the echo, and how tightly.
///
/// 50 ms covers a shell echo with room to spare — the echo itself is about 0.1 ms — and 2 ms is
/// fine enough that the wait stops being what a reader notices. Widening the window costs idle
/// CPU for nothing; narrowing it starts missing echoes on a loaded machine.
const ECHO_WINDOW_MS: u64 = 50;
const ECHO_POLL_MS: u64 = 2;

pub fn server_main(name: &str, file: Option<String>) -> Result<()> {
    crate::broker::reset_session_broker();
    let _broker_route_reset = BrokerRouteReset;
    let mut name = name.to_string();
    let mut path = socket_path(&name)?;
    // Clean a stale socket (previous daemon died without unlinking).
    if path.exists() {
        match crate::sys::control::probe(&path) {
            crate::sys::control::Probe::Dead => {
                let _ = std::fs::remove_file(&path);
            }
            crate::sys::control::Probe::Indeterminate => {
                anyhow::bail!(
                    "session '{name}' has an incompatible or busy control endpoint; \
                     stop its old daemon or run `mars killall`"
                );
            }
            crate::sys::control::Probe::Live => {}
        }
    }
    let listener = crate::sys::control::bind(&path)
        .map_err(|e| anyhow!("cannot create session '{name}': {e} (already running?)"))?;
    let session_instance_id = format!(
        "{:x}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    );
    let shared_instance_id: Arc<str> = Arc::from(session_instance_id.as_str());

    let (tx, rx) = mpsc::channel::<SrvEvent>();
    let gen_counter = Arc::new(AtomicU64::new(0));
    // Shared with connection threads so `mars ls` can report attached state.
    let attached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let tx = tx.clone();
        let gen_counter = gen_counter.clone();
        let attached = attached.clone();
        let session_instance_id = shared_instance_id.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(stream) = conn else { continue };
                let tx = tx.clone();
                let gc = gen_counter.clone();
                let at = attached.clone();
                let session_instance_id = session_instance_id.clone();
                std::thread::spawn(move || {
                    client_connection(stream, tx, gc, at, session_instance_id)
                });
            }
        });
    }

    let had_file = file.is_some();
    let mut app = App::new(file)?;
    app.session_name = Some(name.to_string());
    app.session_instance_id = Some(session_instance_id);
    // If a phone is paired to THIS session, make sure it has a bridge. Nothing else owns that:
    // started by hand it dies with whatever terminal launched it, and under a supervisor it needs
    // a plist and a PATH that both drift. The session knows, and the session is here.
    ensure_bridge(&name);
    // Say so once, in the session, when there is no model: every summary would be a keyword
    // guess and nothing on screen would say why.
    if !crate::agent::AgentConfig::from_env().is_configured() {
        app.notice_no_key();
    }

    // A no-file session opens straight into a terminal (multiplexer default) — or, after a
    // reboot, back into the workspaces it had.
    //
    // Restoring HERE rather than from `mars reboot` is what removes the startup race instead of
    // narrowing it. An external process can only paste `cd` over the socket and hope the shell is
    // listening yet; `nudge_manager` already records what that costs — "the command would be typed
    // into a terminal that is not reading yet and silently vanish". Worse, a swallowed `cd` that is
    // followed by a landed `claude --resume` looks the conversation up in the WRONG folder.
    //
    // In here neither can happen: a cwd is a spawn argument, so the pane is born in the right
    // place and nothing is typed at all; and `Term::send_bytes` already queues behind the prompt
    // probe, so the agent line waits for a shell that is genuinely ready.
    if !had_file && std::env::var("MARS_OPEN_TERMINAL").is_ok() {
        let panes = read_restore(&name);
        if panes.is_empty() {
            app.open_terminal();
        } else {
            let plan = restore_plan(&panes);
            for (i, (p, start)) in panes.iter().zip(plan.iter()).enumerate() {
                if i > 0 {
                    app.new_tab();
                }
                // The id comes back WITH the workspace. Without this the manager's summary for
                // this workspace, and its conversation gist, would be looked up under an id that
                // now belongs to whichever pane happened to land in the same position.
                app.restore_workspace(std::path::Path::new(&p.cwd), start, &p.wid);
                // AND THE NAME A PERSON CHOSE. Applied after the workspace exists, and only when
                // the manifest carries one — a pane that was auto-named stays auto-named, so the
                // label keeps following what the pane is doing. Without this the rename worked on
                // screen and evaporated at the next reboot, which reads as the reboot renaming
                // things rather than as a rename that was never written down.
                if let Some(n) = p.name.as_deref().filter(|n| !n.is_empty()) {
                    app.rename_current_workspace(n);
                }
            }
            app.clear_startup_cwd();
            let lost = panes.iter().zip(&plan).filter(|(p, s)| p.agent && **s == AgentStart::Bare).count();
            if lost > 0 {
                app.notices.push(crate::app::Notice {
                    text: format!(
                        "{lost} agent(s) not reopened: Mars can't tell which conversation. `claude --resume` lists them."
                    ),
                    kind: crate::app::NoticeKind::Info,
                });
            }
            // The manifest just consumed becomes read-only until its promise is delivered —
            // see `restore_hold` for the release conditions. Only panes that will actually START
            // an agent are promised: counting a pane we deliberately left bare would hold the
            // manifest hostage until the deadline for an agent nobody asked to appear.
            let promised = plan.iter().filter(|s| **s != AgentStart::Bare).count();
            if promised > 0 {
                app.restore_promise =
                    Some((promised, crate::worklog::now_secs() + app.tuning.restore_hold_secs));
            }
        }
    }

    let mut client: Option<(crate::sys::control::Stream, u64)> = None;
    let mut term: Option<Terminal<CrosstermBackend<FrameWriter>>> = None;
    // The owner's viewport, tracked separately from its `Terminal` because it is an input to
    // `grid_size` and asking a ratatui terminal its size is not what decides this.
    let mut client_size: Option<(u16, u16)> = None;
    // Extra render targets — browsers, second screens. Never owners: nothing in here can evict
    // the client, and losing one costs that target and nothing else.
    let mut mirrors: Vec<MirrorTarget> = Vec::new();
    // The session's own screen. Rendered once per tick at one size and copied to every target;
    // see `GridBackend` for why a second direct render was catastrophic rather than merely
    // wasteful. Starts at a placeholder size that is replaced before the first draw, because
    // nothing is drawn at all until some target exists to say what the size should be.
    let mut grid = make_grid(120, 32)?;
    let mut grid_dims = (120u16, 32u16);
    // What surrounds the focused pane's text at the current layout — tab bar, frame, status line —
    // measured on each render so a pane-only mirror can ask for its pane to be its own size.
    let mut chrome = (0u16, 0u16);
    // Who typed most recently. `None` until somebody does, which is why merely attaching moves
    // nothing: with no input recorded the owner decides, exactly as before.
    let mut last_input: Option<LastInput> = None;
    // WHEN SOMEBODY LAST TYPED, for the adaptive poll below. An `Instant` rather than a flag,
    // because the window has to close on its own — a flag would need clearing from wherever the
    // last keystroke happened to be handled.
    let mut last_input_at = std::time::Instant::now() - Duration::from_secs(3600);
    let mut latest_client_gen = 0;
    // Read-only mobile subscribers (the Rover phone bridge). Separate from the
    // owning client so a glance never takes over; board/briefing frames are
    // pushed here on a throttled cadence and dead streams are pruned on write.
    let mut subscribers: Vec<crate::sys::control::Stream> = Vec::new();
    // Whether a phone was attached on the previous iteration. `None` until the first pass, which
    // forces one write at boot: a daemon that restarted while a phone was connected would
    // otherwise inherit a `watched: true` from its predecessor and, on the next reconnect,
    // measure the absence from an attach that happened in another process's lifetime.
    let mut presence_watched: Option<bool> = None;
    let mut last_mobile_push: Option<std::time::Instant> = None;
    // The watched pane pushes on its OWN, much tighter clock, and only when the screen actually
    // changed. Coupling it to the board's ~1 Hz status cadence meant a keystroke could take a
    // full second to come back — the renderer was never the latency, the schedule was.
    let mut last_pane_push: Option<std::time::Instant> = None;
    // The manager repo is refreshed on its own clock, independent of whether a phone is
    // listening: the whole point of an ambient layer is that the cards already exist when
    // somebody finally looks.
    let mut last_manager: Option<std::time::Instant> = None;
    // What the last written backup looked like, so a change can be seen the moment it happens.
    let mut last_shape_sig: Vec<(crate::tab::TabId, String)> = Vec::new();
    // Per-pane read cursor into the terminal's line log, so each snapshot carries what is NEW.
    // In memory deliberately: a daemon restart just means the first snapshot has a tail and no
    // delta, which is the honest answer — we genuinely did not watch that stretch.
    let mut pane_cursors: std::collections::HashMap<usize, u64> = std::collections::HashMap::new();
    // The previous snapshot's tail per pane, so "what is new" can be computed for a pane that
    // repaints instead of scrolling. In memory deliberately, like the cursor above: a daemon
    // restart just means the first snapshot has a tail and no delta, which is the honest answer.
    let mut last_tail: std::collections::HashMap<usize, Vec<String>> = std::collections::HashMap::new();
    let mut last_pane_json: Option<String> = None;
    let mut watched_pane: Option<usize> = None;
    let mut watcher = 0;
    // Whether the watched pane is streamed as raw PTY bytes (the xterm.js renderer) rather
    // than ~1 Hz ANSI snapshots. Carries the pane's raw tap, so it's cleared when the last
    // phone drops (below) to stop the reader thread from buffering output nobody reads.
    let mut watch_raw = false;
    // Which pane the raw subscriber has already been seeded with (None = needs a seed).
    let mut seeded_pane: Option<usize> = None;

    loop {
        // Only spend LLM tokens on Rover's map/reduce while a phone is glancing in.
        // (Dead streams are pruned on the next push; a one-tick lag is harmless.)
        app.rover_active = !subscribers.is_empty();
        // The free enrichment answers to a wider question: will anyone READ this board. The
        // manager's snapshot tick below reads every session on this host for as long as the
        // daemon lives, and a phone serves only one session at a time — so keying the board's
        // contents to the phone left every other session unable to say what it was running.
        app.board_has_reader = app.rover_active || app.tuning.manager_snapshot_secs > 0;
        // Record the edge, not the state: the manager needs to know when somebody started
        // looking and how long they had been away, which is a fact about a transition.
        if presence_watched != Some(app.rover_active) {
            if let Some(name) = app.session_name.as_deref() {
                crate::manager::mark_presence(name, app.rover_active, crate::worklog::now_secs());
            }
            presence_watched = Some(app.rover_active);
        }
        // The last phone dropped while raw-watching → stop capturing its pane's output.
        if subscribers.is_empty() {
            seeded_pane = None;
        }
        if subscribers.is_empty() && watch_raw {
            if let Some(p) = watched_pane {
                app.disable_pane_raw_tap(p);
            }
            watch_raw = false;
            watched_pane = None;
            last_pane_json = None; // next watch must seed, never be suppressed as 'unchanged'
            app.mobile_reflow = None;
        }
        app.tick();
        // Draw only when visible state moved — the frames go to the client over
        // the socket (and thus over SSH), so an idle no-op draw is a wasted packet
        // that contends with the user's own keystrokes.
        if std::mem::take(&mut app.needs_redraw) {
            // ONE RENDER, AT ONE SIZE, THEN COPIES.
            //
            // `ui::render` resizes the panes' PTYs to whatever it is drawing at, so calling it
            // once per target did not produce one picture per target — it fought over the size of
            // the session itself, twice a frame. See `GridBackend`.
            //
            // Everything below this line is a copy, and a copy cannot resize anything.
            if let Some(want) = grid_size(client_size, &mirrors, last_input, chrome) {
                if want != grid_dims {
                    // Rebuilt rather than resized: a fresh `Terminal` has an empty previous
                    // buffer, so the next draw is a full repaint, which is exactly what a size
                    // change needs.
                    grid = make_grid(want.0, want.1)?;
                    grid_dims = want;
                }
                if let Err(e) = grid.draw(|f| ui::render(f, &mut app)) {
                    debug_log(&format!("srv: grid draw error: {e}"));
                }
                let src = grid.backend();
                let cursor = src.cursor();
                let pane_text = app.focused_pane_text_rect();
                if let Some(r) = pane_text {
                    chrome = (grid_dims.0.saturating_sub(r.width), grid_dims.1.saturating_sub(r.height));
                }

                if let Some(t) = term.as_mut() {
                    if let Err(e) = t.draw(|f| blit(f, &src.buf, cursor)) {
                        debug_log(&format!("srv: draw error: {e}"));
                    }
                    // A copy queues an OSC 52 escape: append it raw after the
                    // frame so it reaches the client's real terminal (and through
                    // ssh, the clipboard of the machine the user is sitting at).
                    if let Some(osc) = app.take_osc() {
                        let w = t.backend_mut(); // CrosstermBackend forwards Write to the FrameWriter
                        let _ = w.write_all(osc.as_bytes());
                        // Disambiguated: `Backend` is in scope now and also has a `flush`. The
                        // one we want is the writer's, which is what ships the Output frame.
                        let _ = std::io::Write::flush(w);
                    }
                }
                // EVERY TARGET IN THE SAME PASS, which is what makes one `needs_redraw` enough.
                //
                // The flag is consumed by `mem::take` above, so a design that drew the client here
                // and the mirrors on some later tick would have the first one to run clear the
                // flag and starve the rest. Drawing them together sidesteps that entirely rather
                // than replacing one flag with N.
                //
                // No OSC 52 here: a clipboard belongs to the person at the keyboard, and a mirror
                // is a second pair of eyes, not a second pair of hands.
                mirrors.retain_mut(|m| {
                    // Tell it the truth about its own view BEFORE the frame it applies to: a
                    // mirror that is not the grid's size is seeing a crop, and it cannot work
                    // that out from bytes that are a valid frame of a screen it has never been
                    // told the size of.
                    // WHOSE SIZE THIS IS, from THIS mirror's point of view.
                    //
                    // It reported `client_size.is_some()` — "a TUI client exists somewhere" — which
                    // is true for the entire life of a normal session and says nothing about whose
                    // shape the grid currently has. A mirror that had just claimed the grid by
                    // being typed into was still told the size was the desk's, so it went on
                    // letterboxing a grid that was already its own: the fit stayed inexact no
                    // matter what the client did, because the fact it was reacting to was a
                    // different fact than the one it needed.
                    //
                    // The question a mirror is actually asking is "is this MY size" — so the
                    // answer is computed against the same `last` that decided the grid.
                    let mine = matches!(last_input, Some(LastInput::Mirror(id)) if id == m.id);
                    // A pane-only mirror is told the size of what it is sent: the pane, not the
                    // grid around it. While the pane is not what owns the screen it falls back to
                    // the whole frame, so an open bar or prompt is never cropped out of view.
                    let crop = m.pane.and(pane_text);
                    let view = crop.map(|r| (r.width, r.height)).unwrap_or(grid_dims);
                    if m.announced != Some(view) {
                        let frame = ServerFrame::GridSize {
                            cols: view.0,
                            rows: view.1,
                            desk: !mine,
                        };
                        if write_frame(&mut m.sock, &frame).is_err() {
                            return false;
                        }
                        m.announced = Some(view);
                    }
                    // BEFORE the bytes, so a client reading in order stamps arrival against the
                    // frame that actually carried the echo rather than the one after it.
                    if let Some(seq) = m.pending_ack.take() {
                        let _ = write_frame(&mut m.sock, &ServerFrame::MirrorAck { seq });
                    }
                    match crop {
                        Some(r) => draw_whole(&mut m.term, &m.hold, |f| {
                            blit_from(f, &src.buf, cursor, Position::new(r.x, r.y), Some(r))
                        })
                        .is_ok(),
                        None => draw_whole(&mut m.term, &m.hold, |f| blit(f, &src.buf, cursor)).is_ok(),
                    }
                });
            }
        }

        // THE ECHO WAS WAITING A WHOLE POLL INTERVAL, not half of one.
        //
        // `app.tick()` drains PTY output by polling; nothing wakes the loop when a PTY becomes
        // readable. The keystroke IS an event, so it wakes the loop and resets the timer — and
        // then the shell echoes about 0.1 ms later, which is not an event, so the echo sits until
        // the full interval times out. The naive reading of a 16 ms poll is a mean 8 ms wait; the
        // real one is 16 ms every time, because typing always restarts the clock immediately
        // before the byte it is waiting for arrives.
        //
        // So the loop polls tightly for a moment after input and idles at its normal cadence
        // otherwise. Idle CPU is untouched — the window only opens after somebody types, and the
        // worst case is 50 ms of 500 Hz polling per keystroke, which is what a terminal emulator
        // does continuously.
        let wait = if last_input_at.elapsed() < Duration::from_millis(ECHO_WINDOW_MS) {
            ECHO_POLL_MS
        } else {
            app.tuning.poll_interval_ms
        };
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(SrvEvent::Attach {
                stream,
                cols,
                rows,
                gen,
                broker_sock,
                broker_capability,
            }) => {
                if gen <= latest_client_gen {
                    let _ = send_exit(&stream, "detached: a newer client already attached");
                    continue;
                }
                if let Err(e) =
                    crate::broker::set_session_broker(broker_sock, broker_capability)
                {
                    let _ = send_exit(&stream, &format!("invalid broker handoff: {e}"));
                    continue;
                }
                latest_client_gen = gen;
                if let Some((old, _)) = client.take() {
                    let _ = send_exit(&old, "detached: another client attached");
                }
                client = Some((stream.try_clone()?, gen));
                term = Some(make_terminal(stream, cols, rows)?);
                // The owner is the session's size, so a new one changes it — and a mirror that
                // was deciding the size in an empty room stops deciding it here.
                client_size = Some((cols, rows));
                attached.store(true, Ordering::SeqCst);
                app.needs_redraw = true; // fresh client → full repaint
                app.on_attach(); // W7: "where was I?" briefing from the detach diff
                if let Some(t) = term.as_mut() {
                    if let Err(e) = t.clear() {
                        debug_log(&format!("srv: clear error: {e}"));
                    }
                }
            }
            Ok(SrvEvent::Input { event, gen }) => {
                if client.as_ref().is_some_and(|(_, current)| *current == gen) {
                    match event {
                        InputEvent::Resize(cols, rows) => {
                            if let Some((s, _)) = client.as_ref() {
                                term = Some(make_terminal(s.try_clone()?, cols, rows)?);
                                client_size = Some((cols, rows));
                                if let Some(t) = term.as_mut() {
                                    let _ = t.clear();
                                }
                                app.needs_redraw = true;
                            }
                        }
                        ev => {
                            let visible = ev.forces_redraw();
                            // Real desk interaction → mars is active again; drop Rover's
                            // takeover so the next render sizes panes back to the layout.
                            if visible {
                                app.mobile_reflow = None;
                                // …and the desk is where the work is, so the grid is its shape.
                                last_input = Some(LastInput::Owner);
                                last_input_at = std::time::Instant::now();
                            }
                            let _ = app.apply_input(ev);
                            if visible {
                                app.needs_redraw = true;
                            }
                        }
                    }
                }
            }
            Ok(SrvEvent::ClientGone(gen)) => {
                if client.as_ref().map(|(_, g)| *g == gen).unwrap_or(false) {
                    client = None;
                    term = None; // keep running headless
                    // Nobody at the desk: whatever mirror is still watching decides the size
                    // now, and will be told so on its next frame.
                    client_size = None;
                    attached.store(false, Ordering::SeqCst);
                    app.on_detach(); // W7: snapshot for the reattach briefing
                    app.autosave(); // the window may have been closed for good
                }
            }
            Ok(SrvEvent::Kill) => {
                app.autosave();
                save_shape(&mut app); // a reboot must not reopen what was on screen a minute ago
                app.quit_reason.get_or_insert_with(|| "kill frame (mars kill / reboot)".into());
                app.should_quit = true; // forced: `mars kill` skips the dirty guard
            }
            Ok(SrvEvent::OpenFile(path)) => {
                app.open_file_in_new_tab(&path);
                app.needs_redraw = true;
            }
            Ok(SrvEvent::Rename(to)) => {
                app.rename_session_to = Some(to);
            }
            Ok(SrvEvent::Board { mut stream }) => {
                let _ = write_frame(&mut stream, &ServerFrame::Board { json: app.mobile_board_json() });
            }
            Ok(SrvEvent::Subscribe { stream }) => {
                subscribers.push(stream);
                // Greet the new subscriber immediately with a full snapshot.
                push_mobile(&mut app, &mut subscribers);
                last_mobile_push = Some(std::time::Instant::now());
            }
            Ok(SrvEvent::Mirror { stream, cols, rows, id, surface, pane }) => {
                // NOTHING IS EVICTED. No `client` assignment, no `send_exit`, no `attached` flag.
                // That is the whole property, and the selfcheck asserts it by watching the
                // client's socket rather than by reading this code.
                let Ok(sock) = stream.try_clone() else {
                    debug_log("srv: mirror: could not clone socket");
                    continue;
                };
                let writer = FrameWriter::new(stream);
                let hold = writer.hold.clone();
                match make_terminal_on(writer, cols, rows) {
                    Ok(mut m) => {
                        let _ = m.clear();
                        // Asking for a pane is asking to see it: bring it forward, so the pane on
                        // the desk and the pane its keys reach are the same one.
                        if let Some(p) = pane {
                            app.focus_pane(p);
                        }
                        mirrors.push(MirrorTarget {
                            surface,
                            pane,
                            id,
                            term: m,
                            hold,
                            sock,
                            cols,
                            rows,
                            announced: None, // so the first frame always carries the grid size
                            pending_ack: None,
                        });
                        app.needs_redraw = true; // a fresh target needs a full frame
                    }
                    Err(e) => debug_log(&format!("srv: mirror terminal: {e}")),
                }
            }
            Ok(SrvEvent::MirrorWheel { up, col, row, id }) => {
                // The wheel claims the grid the same way typing does — it is input, and the
                // target being read is the target being scrolled.
                last_input = Some(LastInput::Mirror(id));
                last_input_at = std::time::Instant::now();
                let kind = if up {
                    crossterm::event::MouseEventKind::ScrollUp
                } else {
                    crossterm::event::MouseEventKind::ScrollDown
                };
                let _ = app.apply_input(InputEvent::Mouse(crossterm::event::MouseEvent {
                    kind,
                    column: col,
                    row,
                    modifiers: crossterm::event::KeyModifiers::NONE,
                }));
                app.needs_redraw = true;
            }
            Ok(SrvEvent::MirrorKeys { data, id, seq }) => {
                // Held until the next frame is drawn for this mirror, which is the frame that
                // carries the echo. Overwriting rather than queueing: typing faster than the
                // session redraws means the intervening stamps were answered by the same frame,
                // and reporting the newest is what makes the number a latency rather than a
                // backlog.
                if let Some(q) = seq {
                    if let Some(m) = mirrors.iter_mut().find(|m| m.id == id) {
                        m.pending_ack = Some(q);
                    }
                }
                // Typing here makes this the target the session is drawn for. Attaching did not.
                last_input = Some(LastInput::Mirror(id));
                last_input_at = std::time::Instant::now();
                // Applied exactly like a client's keys, minus the ownership gate — a mirror types
                // without owning. Anything that reaches this socket could already `Attach` and
                // take the session outright, so this is the same authority by a path that throws
                // nobody off.
                for key in decode_keys(data.as_bytes()) {
                    let ev = InputEvent::Key(key);
                    let visible = ev.forces_redraw();
                    if visible {
                        app.mobile_reflow = None;
                    }
                    let _ = app.apply_input(ev);
                    if visible {
                        app.needs_redraw = true;
                    }
                }
            }
            Ok(SrvEvent::Explain { pane }) => app.explain_pane(pane),
            Ok(SrvEvent::PaneInput { pane, data }) => {
                // The phone answered a prompt — write it to that pane's terminal.
                app.write_to_pane(pane, &data);
            }
            Ok(SrvEvent::BindChat { pane, chat }) => {
                app.bind_chat(pane, chat);
                app.needs_redraw = true;
            }
            Ok(SrvEvent::StartWork { id, cwd, task, copy }) => {
                app.start_work(id, cwd.into(), &task, copy);
                app.needs_redraw = true;
            }
            Ok(SrvEvent::AssignBrief { pane, brief }) => {
                // THE ONE PLACE THIS CAN BE REFUSED, AND IT FAILS CLOSED.
                //
                // The worker deny-list used to ride on the spawn command. Assignment now targets a
                // pane that already holds an agent, so there is no spawn left to carry it — and an
                // absent deny-list is invisible rather than loud. So the scope is read off the argv
                // of the process actually running, here, in the only process that has its pid, and
                // a pane that was not started as a worker is told why rather than handed a brief.
                match app.assign_brief_to_pane(pane, &brief) {
                    Ok(()) => {}
                    Err(why) => app.write_to_pane(pane, &format!("\r# mars: {why}\r")),
                }
            }
            Ok(SrvEvent::DraftBrief { pane, title, decisions }) => {
                // Same gate, other role. The refusal is written into the pane rather than dropped
                // for the same reason: a press whose failure is invisible reads as a broken app.
                match app.draft_brief_on_pane(pane, &title, &decisions) {
                    Ok(_id) => {}
                    Err(why) => app.write_to_pane(pane, &format!("\r# mars: {why}\r")),
                }
            }
            // Somebody else is watching now: a late goodbye must not blank their screen.
            Ok(SrvEvent::WatchPane { pane: None, conn, .. }) if conn != watcher => {}
            Ok(SrvEvent::WatchPane { pane, cols, rows, raw, conn }) => {
                watcher = conn;
                let raw = raw && pane.is_some();
                // Switching panes or leaving raw mode → stop capturing the old pane's output.
                if watch_raw {
                    if let Some(prev) = watched_pane {
                        if Some(prev) != pane || !raw {
                            app.disable_pane_raw_tap(prev);
                        }
                    }
                }
                watched_pane = pane;
                last_pane_json = None; // a new pane (or a reflow) must seed, not be deduped away
                watch_raw = raw;
                if watch_raw {
                    if let Some(p) = pane {
                        app.enable_pane_raw_tap(p);
                    }
                }
                // Rover takes over the pane's size while watching: reflow it to the phone's
                // width even with a desktop attached (the render honours `mobile_reflow`).
                // Mars reclaims it the instant the desk user interacts (SrvEvent::Input), or the
                // phone goes. The redraw is what resizes the pane, so it must follow either way.
                match (pane, cols, rows) {
                    (Some(p), Some(c), Some(r)) => {
                        app.mobile_reflow = Some((p, r, c));
                        app.resize_pane_to(p, r, c);
                    }
                    _ => app.mobile_reflow = None,
                }
                app.needs_redraw = true;
                // Raw mode: SEED xterm.js with the current screen so it starts in sync; byte
                // deltas then stream on each tick below. Seed ONLY when the watched pane
                // changes — a phone re-watches on every grid nudge (keyboard, command bar,
                // rotation, font load) and reseeding each time wipes the client's accumulated
                // scrollback, which is why history kept vanishing mid-session.
                let seed_now = watch_raw && seeded_pane != pane;
                if seed_now {
                    seeded_pane = pane;
                }
                if !watch_raw {
                    seeded_pane = None;
                }
                if seed_now {
                    if let Some(p) = pane {
                        if let Some(seed) = app.pane_raw_seed(p) {
                            let b64 = B64.encode(&seed);
                            subscribers.retain_mut(|s| {
                                write_frame(s, &ServerFrame::PaneOutput { pane: p, b64: b64.clone() }).is_ok()
                            });
                        }
                    }
                }
            }
            Ok(SrvEvent::RoverGreeting(text)) => {
                app.rover_greeting = text;
            }
            Ok(SrvEvent::PaneHistory { pane, lines }) => {
                if let Some((bytes, rows, total)) = app.pane_history(pane, lines) {
                    let b64 = B64.encode(&bytes);
                    subscribers.retain_mut(|s| {
                        write_frame(s, &ServerFrame::PaneHistory { pane, b64: b64.clone(), lines: rows, total }).is_ok()
                    });
                }
            }
            Ok(SrvEvent::PaneLines { pane, from, to }) => {
                if let Some((from, first, total, rows)) = app.pane_lines(pane, from, to) {
                    let rows: Vec<String> = rows.iter().map(|r| B64.encode(r)).collect();
                    subscribers.retain_mut(|s| {
                        write_frame(
                            s,
                            &ServerFrame::PaneLines { pane, from, first, total, rows: rows.clone() },
                        )
                        .is_ok()
                    });
                }
            }
            Ok(SrvEvent::NewAgent) => {
                // Same additive shape as NewTerminal, one promise further: the tab is born and the
                // agent is launched into it once the shell is reading. The desk client's ownership
                // is untouched, and the pane surfaces on the next board push like any other — with
                // a `chat` on it as soon as the agent files one.
                app.new_tab();
                app.open_agent_pane();
                app.needs_redraw = true;
            }
            Ok(SrvEvent::NewTerminal) => {
                // Phone tapped "New terminal": open a terminal in a new tab (additive — the
                // desktop client's ownership is untouched). It surfaces on the next board push.
                app.new_tab();
                app.open_terminal();
                app.needs_redraw = true;
            }
            Ok(SrvEvent::RenameWorkspace { pane, to }) => {
                // Additive, like NewTerminal: the phone names a workspace without taking the
                // session. A pane that has since closed simply renames nothing.
                if app.rename_workspace_of_pane(pane, &to) {
                    app.needs_redraw = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        // WRITE THE BACKUP THE MOMENT THE SHAPE CHANGES, not only on the tick.
        //
        // The tick is a minute apart, and a session can be removed with no warning at all — a
        // hosted machine put to sleep, a laptop losing power. A workspace opened ten seconds
        // before that was simply not in the manifest, so it did not come back. Opening, closing
        // and naming a workspace are rare, so writing on each one costs nothing; the tick still
        // runs and keeps the slower-moving facts (is an agent running, which conversation) fresh.
        let shape_sig: Vec<(crate::tab::TabId, String)> =
            app.tabs.iter().filter(|t| !t.hidden).map(|t| (t.id, t.name.clone())).collect();
        if shape_sig != last_shape_sig {
            last_shape_sig = shape_sig;
            save_shape(&mut app);
        }

        // Refresh ~/.mars/manager. Deliberately fed from `mobile_board_json()` — the exact
        // bytes the phone sees — so the manager can never describe a world Rover does not
        // show. Failures are ignored: a full disk must not take the session down.
        let mgr_secs = app.tuning.manager_snapshot_secs;
        if mgr_secs > 0 {
            let mgr_due = last_manager
                .map(|t| t.elapsed() >= Duration::from_secs(mgr_secs))
                .unwrap_or(true);
            if mgr_due {
                last_manager = Some(std::time::Instant::now());
                let json = app.mobile_board_json();
                let keep = app.tuning.manager_snapshot_keep as usize;
                let origin = std::env::var("MARS_ORIGIN")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "local".to_string());
                // No repo path passed: `tick_session` derives it, so this call site cannot send
                // writes somewhere the runtime isolation does not cover.
                let now = crate::worklog::now_secs();
                // What each pane has printed: the last 20 lines for where it landed, and
                // everything since we last looked for what changed. Capped, because one runaway
                // logger must not become the whole prompt.
                let mut out = serde_json::Map::new();
                for (pid, pane) in app.panes.iter() {
                    let crate::pane::PaneContent::Terminal(tid) = pane.content else { continue };
                    let Some(term) = app.terms.get(&tid) else { continue };
                    let (_, _, total, _) = term.lines(0, 0);
                    let cursor = pane_cursors.get(&tid).copied().unwrap_or(total);
                    let take = |from: u64, to: u64| -> Vec<String> {
                        let (_, _, _, rows) = term.lines(from, to);
                        rows.iter().map(|r| crate::manager::plain(r))
                            .filter(|l| !l.trim().is_empty()).collect()
                    };
                    let scrolled = take(total.saturating_sub(MANAGER_DELTA_CAP).max(cursor), total);
                    // The tail is the VISIBLE SCREEN, not the log. `capture()` only harvests rows
                    // that scrolled OFF, so a pane whose output fits on screen has an entirely
                    // empty line log — which is why every snapshot carried tail=0, delta=0 and the
                    // agent had nothing to summarise. Screen for where it landed, log for what
                    // streamed past: that is the split the two fields were always meant to be.
                    //
                    // `contents()`, NOT `rows_formatted()`. vt100 encodes a run of blank cells
                    // between two styled ones as a cursor MOVE rather than as spaces, and
                    // stripping escapes then deletes the gap along with the escape — so a
                    // styled TUI reached the agent as "meta agentexiststoansweris". The words
                    // the manager reads were being welded together by the very step meant to
                    // make them readable.
                    let screen = term.screen();
                    let tail: Vec<String> = screen
                        .contents()
                        .lines()
                        .map(|l| l.trim_end().to_string())
                        .filter(|l| !l.trim().is_empty())
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .take(MANAGER_TAIL as usize)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    pane_cursors.insert(tid, total);
                    // What is NEW since the last snapshot.
                    //
                    // The log only holds rows that scrolled OFF the top, so for a full-screen TUI
                    // that repaints in place — an agent pane, vim, htop — it is permanently empty.
                    // Measured on this machine: delta was empty in 147 of 147 pane-records, while
                    // `AGENTS.md` tells the agent an empty delta means "the pane has genuinely not
                    // moved, and that is your licence to skip it". So it skipped everything, wrote
                    // nothing for thirteen hours, and its prose aged out of the briefing entirely.
                    //
                    // Diffing consecutive tails covers exactly the case the log cannot see. Both
                    // are kept: the log is the real record for a pane that scrolls, and the diff
                    // is the only record for one that repaints.
                    let prev = last_tail.get(&tid);
                    let delta: Vec<String> = if !scrolled.is_empty() {
                        scrolled
                    } else {
                        crate::manager::tail_delta(prev.map(|v| v.as_slice()).unwrap_or(&[]), &tail)
                    };
                    last_tail.insert(tid, tail.clone());
                    out.insert(pid.to_string(), serde_json::json!({ "tail": tail, "delta": delta }));
                }
                // The session's shape, refreshed on the same tick as the snapshot. A reboot reads
                // this to come back as itself; writing it here rather than on shutdown means a
                // daemon that is killed outright still leaves one behind.
                save_shape(&mut app);
                let output = serde_json::Value::Object(out);
                let _ = crate::manager::tick_session(
                    &origin,
                    &json,
                    now,
                    keep,
                    app.tuning.manager_detail_min_secs,
                    app.tuning.manager_agent_stale_secs,
                    &output,
                );
                // …and, far more rarely, wake the agent. `agent_tick` owns every gate — the
                // cross-daemon lock, the cadence flag file, the floor, and whether there is any
                // unconsumed work at all — so this call site cannot accidentally spend tokens.
                let agent_secs = app.tuning.manager_agent_secs;
                if agent_secs > 0 {
                    let owner = app
                        .session_instance_id
                        .clone()
                        .unwrap_or_else(|| origin.clone());
                    if let Some(line) = crate::manager::agent_tick(&json, now, agent_secs, &owner) {
                        // Only advance the cadence once the turn is actually in the pane.
                        if app.nudge_manager(&line) {
                            crate::manager::mark_run(&json, now);
                        }
                    }
                }
            }
        }

        // Push the board/briefing to any phone glancing in, on a throttled
        // cadence (the tick loop runs every poll_interval_ms — far too chatty
        // for a LAN push). Inert when nobody's subscribed.
        if !subscribers.is_empty() {
            // Raw byte streaming (the xterm.js renderer): flush the watched pane's output
            // deltas every loop iteration for liveness — NOT gated by the 1 Hz snapshot
            // cadence. xterm.js owns the grid client-side, so no server snapshot is sent.
            if watch_raw {
                if let Some(p) = watched_pane {
                    match app.take_pane_raw_delta(p) {
                        Some(bytes) if !bytes.is_empty() => {
                            let b64 = B64.encode(&bytes);
                            subscribers.retain_mut(|s| {
                                write_frame(s, &ServerFrame::PaneOutput { pane: p, b64: b64.clone() }).is_ok()
                            });
                        }
                        _ => {}
                    }
                }
            }
            let due = last_mobile_push
                .map(|t| {
                    t.elapsed()
                        >= Duration::from_millis(app.tuning.mobile_push_interval_ms.max(1))
                })
                .unwrap_or(true);
            if due {
                push_mobile(&mut app, &mut subscribers);
                last_mobile_push = Some(std::time::Instant::now());
            }
            // The watched pane's live screen, on its own clock. Only the DOM/ANSI renderer needs
            // this snapshot; the raw path streams bytes above instead. An unchanged screen is
            // never resent, so an idle pane costs one string compare per tick rather than a
            // frame on the wire and a full re-render on the phone.
            let pane_due = last_pane_push
                .map(|t| {
                    t.elapsed()
                        >= Duration::from_millis(app.tuning.mobile_pane_interval_ms.max(1))
                })
                .unwrap_or(true);
            if pane_due && !watch_raw {
                if let Some(p) = watched_pane {
                    if let Some(json) = app.pane_screen_json(p) {
                        if last_pane_json.as_deref() != Some(json.as_str()) {
                            last_pane_json = Some(json.clone());
                            subscribers.retain_mut(|s| {
                                write_frame(s, &ServerFrame::PaneScreen { json: json.clone() }).is_ok()
                            });
                        }
                    }
                }
                last_pane_push = Some(std::time::Instant::now());
            }
        }

        // Live rename (from the editor's RenameSession action or `mars rename`).
        if let Some(to) = app.rename_session_to.take() {
            match socket_path(&to) {
                Ok(new_path) if new_path != path => {
                    if new_path.exists() {
                        app.status_msg = Some(format!("session '{to}' already exists"));
                    } else if std::fs::rename(&path, &new_path).is_ok() {
                        if let (Ok(from), Ok(into)) = (born_path(&name), born_path(&to)) {
                            let _ = std::fs::rename(from, into);
                        }
                        path = new_path;
                        name = to.clone();
                        app.session_name = Some(to);
                        app.status_msg = Some(format!("session renamed to '{name}'"));
                    } else {
                        app.status_msg = Some("session rename failed".into());
                    }
                }
                Ok(_) => {}
                Err(e) => app.status_msg = Some(format!("bad session name: {e}")),
            }
        }

        if app.detach_requested {
            app.detach_requested = false;
            // Snapshot for the reattach shift report BEFORE dropping the client —
            // the intended "quit = detach" path (C-x C-c) must arm the save-state
            // restore exactly like an accidental disconnect (ClientGone) does.
            app.on_detach();
            if let Some((s, _)) = client.take() {
                let _ = send_exit(&s, &format!("detached — reattach with: mars --resume {name}"));
            }
            term = None;
            attached.store(false, Ordering::SeqCst);
            app.autosave();
        }
        if app.should_quit {
            if let Some((s, _)) = client.take() {
                let _ = send_exit(&s, "session ended");
            }
            // The death note, timestamped. "ended cleanly" alone made the August 5 exit a
            // forensic dead end — every quit now says what asked for it and when.
            eprintln!(
                "[mars] {} quitting: {}",
                crate::manager::iso(crate::worklog::now_secs()),
                app.quit_reason.as_deref().unwrap_or("unknown — should_quit set without a reason")
            );
            break;
        }
    }

    app.save_state_now();
    let _ = std::fs::remove_file(&path);
    forget_born(&name);
    Ok(())
}

pub fn debug_log(msg: &str) {
    if let Ok(path) = std::env::var("MARS_DEBUG_LOG").or_else(|_| std::env::var("ARES_DEBUG_LOG")) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let _ = writeln!(f, "[{ms}] {msg}");
        }
    }
}

/// Per-connection thread: handshake, then pump client frames into the server.
fn client_connection(
    stream: crate::sys::control::Stream,
    tx: mpsc::Sender<SrvEvent>,
    gc: Arc<AtomicU64>,
    attached: Arc<std::sync::atomic::AtomicBool>,
    session_instance_id: Arc<str>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let Ok(read_half) = stream.try_clone() else { return };
    let mut reader = BufReader::new(read_half);

    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => return, // liveness ping or dead peer — not a real client
        Err(e) => { debug_log(&format!("hello: read err {e}")); return; }
        Ok(_) => {}
    }
    let first = serde_json::from_str::<ClientFrame>(line.trim());
    match &first {
        // One-shot management frames: answer and hang up.
        Ok(ClientFrame::Status) => {
            if let Ok(mut w) = stream.try_clone() {
                let _ = write_frame(&mut w, &ServerFrame::Status {
                    attached: attached.load(Ordering::SeqCst),
                    version: VERSION.to_string(),
                    started_ts: daemon_started_ts(),
                    instance_id: session_instance_id.to_string(),
                    // Left empty deliberately: the socket FILENAME is the current name (a rename
                    // moves the socket), so `identify()` reads it from the path and this cannot
                    // go stale behind a rename.
                    name: String::new(),
                });
            }
            return;
        }
        Ok(ClientFrame::Board) => {
            if let Ok(w) = stream.try_clone() {
                let _ = w.set_write_timeout(Some(Duration::from_secs(2)));
                let _ = tx.send(SrvEvent::Board { stream: w });
            }
            return;
        }
        Ok(ClientFrame::Kill) => {
            let _ = tx.send(SrvEvent::Kill);
            let _ = send_exit(&stream, "killed");
            return;
        }
        Ok(ClientFrame::Rename { to }) => {
            let _ = tx.send(SrvEvent::Rename(to.clone()));
            let _ = send_exit(&stream, &format!("rename to '{to}' requested"));
            return;
        }
        Ok(ClientFrame::BindChat { pane, chat }) => {
            let _ = tx.send(SrvEvent::BindChat { pane: *pane, chat: chat.clone() });
            return;
        }
        Ok(ClientFrame::StartWork { id, cwd, task, copy }) => {
            let _ = tx.send(SrvEvent::StartWork { id: id.clone(), cwd: cwd.clone(), task: task.clone(), copy: *copy });
            return;
        }
        Ok(ClientFrame::Open { path }) => {
            let _ = tx.send(SrvEvent::OpenFile(path.clone()));
            let _ = send_exit(&stream, &format!("opening '{path}'"));
            return;
        }
        // Assign and draft arrive two ways and BOTH have to be handshakes here.
        //
        // From the bridge they ride mid-stream on a connection that opened with `Subscribe`, and
        // that path works. From `mars brief assign` at the desk they are the first and only frame
        // on the connection — and the first frame is a handshake, so an unlisted one is read,
        // matched against nothing, and dropped. The CLI printed "sent" over a frame the daemon
        // discarded: no error at either end, a worker that never heard anything, and a person who
        // believes they assigned work. Listed here, and the caller is told what happened rather
        // than assuming.
        Ok(ClientFrame::AssignBrief { pane, brief }) => {
            let _ = tx.send(SrvEvent::AssignBrief { pane: *pane, brief: brief.clone() });
            let _ = send_exit(&stream, &format!("{brief} sent to pane {pane}"));
            return;
        }
        Ok(ClientFrame::DraftBrief { pane, title, decisions }) => {
            let _ = tx.send(SrvEvent::DraftBrief {
                pane: *pane,
                title: title.clone(),
                decisions: decisions.clone(),
            });
            let _ = send_exit(&stream, &format!("drafting {title:?} in pane {pane}"));
            return;
        }
        Ok(ClientFrame::Mirror { cols, rows, surface, pane }) => {
            // Non-takeover, exactly like `Subscribe` — it registers a stream and never touches
            // client ownership. The difference is what it receives: rendered frames, not board
            // JSON.
            let _ = stream.set_read_timeout(None);
            let mid = MIRROR_IDS.fetch_add(1, Ordering::SeqCst);
            let Ok(render_stream) = stream.try_clone() else { return };
            let _ = render_stream.set_write_timeout(Some(Duration::from_secs(2)));
            if tx.send(SrvEvent::Mirror { stream: render_stream, cols: *cols, rows: *rows, id: mid, surface: surface.clone(), pane: *pane }).is_err() {
                return;
            }
            // Held open — dropping here would close the socket the daemon is drawing to — and
            // read, because this is also the channel the browser types on.
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                match serde_json::from_str(line.trim()) {
                    Ok(ClientFrame::MirrorKeys { data, seq }) => {
                        if tx.send(SrvEvent::MirrorKeys { data, id: mid, seq }).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::MirrorWheel { up, col, row }) => {
                        if tx.send(SrvEvent::MirrorWheel { up, col, row, id: mid }).is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
        Ok(ClientFrame::Subscribe) => {
            // Non-takeover read channel: register for board/briefing pushes
            // WITHOUT sending an Attach, so the owning desktop client keeps the
            // session. Modeled on the Status side-channel above.
            let _ = stream.set_read_timeout(None);
            let _ = reader.get_ref().set_read_timeout(None);
            let Ok(push_stream) = stream.try_clone() else { return };
            let _ = push_stream.set_write_timeout(Some(Duration::from_secs(2)));
            if tx.send(SrvEvent::Subscribe { stream: push_stream }).is_err() {
                return;
            }
            // Keep this connection alive so the server's push clone stays open;
            // drain and ignore any inbound frames. Action handling (answer /
            // summarize / jump / restart / run) is the serve.rs bridge's job —
            // TODO(serve.rs): translate ClientAction frames to daemon ops here
            // or in the bridge. Return on EOF; the server prunes the dead push
            // stream on its next write.
            let conn = SUBSCRIBER_IDS.fetch_add(1, Ordering::SeqCst);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                // What a non-takeover subscriber may send: pane-targeted input (answering
                // a prompt) and watch/unwatch a pane's screen. Everything else is ignored.
                match serde_json::from_str::<ClientFrame>(line.trim()) {
                    Ok(ClientFrame::PaneInput { pane, data }) => {
                        if tx.send(SrvEvent::PaneInput { pane, data }).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::Explain { pane }) => {
                        if tx.send(SrvEvent::Explain { pane }).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::AssignBrief { pane, brief }) => {
                        if tx.send(SrvEvent::AssignBrief { pane, brief }).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::DraftBrief { pane, title, decisions }) => {
                        if tx.send(SrvEvent::DraftBrief { pane, title, decisions }).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::WatchPane { pane, cols, rows, raw }) => {
                        if tx.send(SrvEvent::WatchPane { pane, cols, rows, raw, conn }).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::NewAgent) => {
                        if tx.send(SrvEvent::NewAgent).is_err() {
                            return;
                        }
                    }
                    Ok(ClientFrame::NewTerminal) => {
                        if tx.send(SrvEvent::NewTerminal).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::RenameWorkspace { pane, to }) => {
                        if tx.send(SrvEvent::RenameWorkspace { pane, to }).is_err() {
                            break;
                        }
                    }
                    // End the session from a subscriber (the phone's end_session card). Kill
                    // was only honoured as a connection's FIRST frame — the `mars kill` path —
                    // so the bridge's forwarded Kill was read here and silently dropped: the
                    // card charged red, the daemon shrugged.
                    Ok(ClientFrame::Kill) => {
                        if tx.send(SrvEvent::Kill).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::PaneHistory { pane, lines }) => {
                        if tx.send(SrvEvent::PaneHistory { pane, lines }).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::PaneLines { pane, from, to }) => {
                        if tx.send(SrvEvent::PaneLines { pane, from, to }).is_err() {
                            break;
                        }
                    }
                    Ok(ClientFrame::RoverGreeting { text }) => {
                        if tx.send(SrvEvent::RoverGreeting(text)).is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            // A phone that loses signal never says it stopped watching.
            let _ = tx.send(SrvEvent::WatchPane { pane: None, cols: None, rows: None, raw: false, conn });
            return;
        }
        Ok(ClientFrame::BrokerRoute) => {
            let mut w = stream;
            match crate::broker::current_session_broker_route() {
                Ok((broker_sock, broker_capability)) => {
                    let _ = write_frame(
                        &mut w,
                        &ServerFrame::BrokerRoute {
                            session_instance_id: session_instance_id.to_string(),
                            broker_sock,
                            broker_capability,
                        },
                    );
                }
                Err(e) => {
                    let _ = write_frame(
                        &mut w,
                        &ServerFrame::Exit {
                            message: e.to_string(),
                        },
                    );
                }
            }
            return;
        }
        _ => {}
    }
    let Ok(ClientFrame::Hello {
        cols,
        rows,
        version,
        broker_sock,
        broker_capability,
    }) = first else {
        debug_log(&format!("hello parse failed: {:?}", first.err()));
        return;
    };
    if version != SESSION_PROTOCOL_VERSION {
        let _ = send_exit(
            &stream,
            &format!(
                "version mismatch: server session protocol {SESSION_PROTOCOL_VERSION}, \
                 client {version} — restart the session or upgrade Mars"
            ),
        );
        return;
    }
    let _ = stream.set_read_timeout(None);
    // A Windows TcpStream clone retains the Hello deadline on its own handle.
    let _ = reader.get_ref().set_read_timeout(None);

    let gen = gc.fetch_add(1, Ordering::SeqCst) + 1;
    let Ok(attach_stream) = stream.try_clone() else { return };
    if tx.send(SrvEvent::Attach {
        stream: attach_stream,
        cols,
        rows,
        gen,
        broker_sock,
        broker_capability,
    }).is_err() {
        return;
    }

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break, // client disconnected — normal detach/close
            Err(e) => { debug_log(&format!("conn: read err {e}")); break; }
            Ok(_) => {
                let parsed = serde_json::from_str::<ClientFrame>(line.trim());
                let ev = match &parsed {
                    Ok(ClientFrame::Key(k)) => Some(InputEvent::Key(*k)),
                    Ok(ClientFrame::Mouse(m)) => Some(InputEvent::Mouse(*m)),
                    Ok(ClientFrame::Paste(s)) => Some(InputEvent::Paste(s.clone())),
                    Ok(ClientFrame::Resize { cols, rows }) => Some(InputEvent::Resize(*cols, *rows)),
                    _ => {
                        debug_log(&format!("conn: parse failed on {:?}: {:?}", line.trim(), parsed.err()));
                        None
                    }
                };
                if let Some(ev) = ev {
                    if tx.send(SrvEvent::Input { event: ev, gen }).is_err() {
                        break; // server loop gone
                    }
                }
            }
        }
    }
    let _ = tx.send(SrvEvent::ClientGone(gen));
}

// ── Client ───────────────────────────────────────────────────────────────────

pub(crate) fn client_exit_is_error(message: &str) -> bool {
    message.starts_with("version mismatch:") || message.starts_with("invalid broker handoff:")
}

/// Attach the real TTY to a running session.
pub fn client_main(name: &str) -> Result<()> {
    use crossterm::{
        event::{
            DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
            KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
        },
        execute,
        terminal::{
            disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement,
            EnterAlternateScreen, LeaveAlternateScreen,
        },
    };

    let path = socket_path(name)?;
    let stream = crate::sys::control::connect(&path)
        .map_err(|_| anyhow!("no live session '{name}' — see: mars ls"))?;
    let mut writer = stream.try_clone()?;
    let (cols, rows) = crossterm::terminal::size()?;
    let broker_sock = crate::broker::detect_broker_sock();
    let broker_capability = broker_sock
        .as_deref()
        .and_then(crate::broker::broker_capability_for);
    write_frame(
        &mut writer,
        &ClientFrame::Hello {
            cols,
            rows,
            version: SESSION_PROTOCOL_VERSION.to_string(),
            broker_sock,
            broker_capability,
        },
    )?;

    install_panic_restore();
    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
    let enhanced = supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }

    // Server-frame pump: Output → stdout verbatim; Exit → done.
    let (done_tx, done_rx) = mpsc::channel::<(String, bool)>();
    {
        let read_half = stream.try_clone()?;
        std::thread::spawn(move || {
            let mut reader = BufReader::new(read_half);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = done_tx.send(("connection lost".into(), true));
                        break;
                    }
                    Ok(_) => match serde_json::from_str::<ServerFrame>(line.trim()) {
                        // A terminal attach has no browser to time; the stamp is for the mirror.
                        Ok(ServerFrame::MirrorAck { .. }) => {}
                        Ok(ServerFrame::Output { b64 }) => {
                            if let Ok(bytes) = B64.decode(b64) {
                                let mut so = io::stdout().lock();
                                let _ = so.write_all(&bytes);
                                let _ = so.flush();
                            }
                        }
                        Ok(ServerFrame::Exit { message }) => {
                            let failed = client_exit_is_error(&message);
                            let _ = done_tx.send((message, failed));
                            break;
                        }
                        Ok(ServerFrame::Status { .. }) => {} // not expected mid-attach
                        Ok(ServerFrame::BrokerRoute { .. }) => {} // not expected mid-attach
                        Ok(ServerFrame::Board { .. }) => {} // subscriber-only, never on an attach
                        Ok(ServerFrame::Briefing { .. }) => {} // subscriber-only, never on an attach
                        Ok(ServerFrame::PaneScreen { .. }) => {} // subscriber-only, never on an attach
                        Ok(ServerFrame::PaneOutput { .. }) => {} // subscriber-only, never on an attach
                        Ok(ServerFrame::PaneHistory { .. }) => {} // subscriber-only, never on an attach
                        Ok(ServerFrame::PaneLines { .. }) => {} // subscriber-only, never on an attach
                        Ok(ServerFrame::GridSize { .. }) => {} // mirror-only: a real client IS the size
                        Err(_) => {}
                    },
                }
            }
        });
    }

    // Input pump: TTY events → frames.
    let (exit_msg, exit_error);
    loop {
        if let Ok((msg, failed)) = done_rx.try_recv() {
            exit_msg = msg;
            exit_error = failed;
            break;
        }
        if crossterm::event::poll(Duration::from_millis(50))? {
            let frame = match crossterm::event::read()? {
                Event::Key(k) => Some(ClientFrame::Key(k)),
                Event::Mouse(m) => Some(ClientFrame::Mouse(m)),
                Event::Paste(s) => Some(ClientFrame::Paste(s)),
                Event::Resize(c, r) => Some(ClientFrame::Resize { cols: c, rows: r }),
                _ => None,
            };
            if let Some(f) = frame {
                if write_frame(&mut writer, &f).is_err() {
                    // A daemon that refuses the attach says why and hangs up. A key pressed in
                    // that instant finds the socket closed before the reader thread has passed
                    // the reason on, and "connection lost" used to win over the reason.
                    (exit_msg, exit_error) = done_rx
                        .recv_timeout(Duration::from_millis(500))
                        .unwrap_or_else(|_| ("connection lost".into(), true));
                    break;
                }
            }
        }
    }

    disable_raw_mode()?;
    if enhanced {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        io::stdout(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste,
        crossterm::cursor::Show
    );
    if exit_error {
        if exit_msg.starts_with("version mismatch:") {
            let behind = server_behind(&exit_msg).or_else(|| {
                socket_path(name)
                    .ok()
                    .and_then(|p| probe_started(&p))
                    .map(|(_, started)| daemon_is_stale(started))
            });
            let exe = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "mars".into());
            return Err(anyhow!("{exit_msg}\n{}", mismatch_remedy(name, behind, &exe)));
        }
        return Err(anyhow!(exit_msg));
    }
    println!("[mars] {exit_msg}");
    Ok(())
}

// ── CLI entries ──────────────────────────────────────────────────────────────

pub(crate) fn isolate_session_daemon_env(command: &mut std::process::Command) {
    for name in [
        "MARS_SESSION",
        "MARS_SESSION_ID",
        "MARS_AUTH_SOCK",
        "MARS_BROKER_CAPABILITY",
        // Claude Code's own session markers. A daemon started from inside a Claude session (a
        // reboot typed into an agent pane, an agent-run install) inherits them, and every claude
        // it then spawns believes it is a CHILD session: transcript saving off, no session file,
        // no id — which is why restore.json captured chat:"" and a reboot resumed fresh
        // conversations instead of the ones it promised. The daemon outlives whatever started
        // it; its environment must too.
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_CODE_SSE_PORT",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDECODE",
    ] {
        command.env_remove(name);
    }
}

/// `~/.local/state/mars` (or $XDG_STATE_HOME/mars) — daemon logs live here.
fn state_dir() -> Option<PathBuf> {
    let base = std::env::var("XDG_STATE_HOME").map(PathBuf::from).ok().or_else(|| {
        crate::sys::paths::home_dir().map(|h| h.join(".local").join("state"))
    })?;
    let dir = base.join("mars");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// `mars --session <name>`: attach if alive, else spawn the daemon and attach.
/// Lines of scrollback a snapshot carries for context, and the ceiling on how much NEW output one
/// tick may carry. The cap is what keeps a noisy pane from becoming the entire prompt.
const MANAGER_TAIL: u64 = 20;
const MANAGER_DELTA_CAP: u64 = 200;

// ── The bridge belongs to the session ────────────────────────────────────────────────────
//
// Nothing used to own the bridge's existence. It was started by hand, and if that hand happened
// to be a terminal inside the session it bridged, a reboot killed it — the phone lost the machine
// at the moment the reboot succeeded. Handing it to launchd fixed the symptom and introduced a
// plist, an enable flag and a hardcoded PATH: three pieces of configuration that drift, and the
// PATH was wrong within the hour, producing panes where `claude` could not be run.
//
// So the session owns it instead. A daemon knows whether it is the paired session, and it was
// spawned by `mars reboot` from the engineer's own binary — so it already has the right
// environment, and there is nothing to reconstruct or keep in sync. Everything the bridge needs
// is durable and on disk already: which session (this directory), the pairing token, the domain.
//
// The upgrade path then costs nothing. Reboot ends both; the new daemon starts a fresh bridge from
// the binary on disk, and both are current with no supervisor, no exec trick and no second verb.

/// One bridge, one port, one free ngrok tunnel — so exactly one session may own it, and which one
/// is recorded rather than raced for.
pub const BRIDGE_PORT: u16 = 8787;

/// The port the bridge listens on, overridable by `MARS_BRIDGE_PORT`.
///
/// A constant meant one bridge per machine, which is right in normal use and wrong the moment you
/// need to try a new build without stopping the one somebody is using. Overridable, so a second
/// bridge can run beside a live one rather than replacing it.
pub fn bridge_port() -> u16 {
    std::env::var("MARS_BRIDGE_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|p| *p > 1024)
        .unwrap_or(BRIDGE_PORT)
}

fn mars_home() -> Option<PathBuf> {
    crate::sys::paths::home_dir().map(|h| h.join(".mars"))
}

/// The session DIRECTORY that a phone is paired to. The directory, not the name and not the
/// instance: a name is renamed and an instance is minted afresh on every start, and this has to
/// survive both.
pub fn remember_paired_session(dir_id: &str) {
    if let Some(d) = mars_home() {
        let _ = std::fs::create_dir_all(&d);
        let _ = std::fs::write(d.join("serve.session"), dir_id);
    }
}

pub fn paired_session() -> Option<String> {
    let s = std::fs::read_to_string(mars_home()?.join("serve.session")).ok()?;
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Is something already serving the bridge port? Connect rather than look for a process: the
/// question is whether a phone would be answered, and only the socket knows that.
pub fn bridge_listening() -> bool {
    std::net::TcpStream::connect_timeout(
        &([127, 0, 0, 1], bridge_port()).into(),
        Duration::from_millis(300),
    )
    .is_ok()
}

/// Start a bridge for this session if it is the paired one and nothing is serving yet.
///
/// Detached on purpose. The daemon starts it but must not own it as a child — a bridge that dies
/// with its parent is the failure this whole arrangement exists to remove. Being spawned here only
/// decides WHEN it starts; after that it is independent, and the next daemon to boot will notice
/// if it has gone and start another.
pub fn ensure_bridge(name: &str) {
    let Some(dir) = crate::manager::existing_session_dir_pub(name) else { return };
    let Some(dir_id) = dir.file_name().map(|n| n.to_string_lossy().to_string()) else { return };
    if paired_session().as_deref() != Some(dir_id.as_str()) {
        return; // somebody else's phone, or nothing paired yet
    }
    if bridge_listening() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("pair").arg(name);
    // Its own log, because nobody is watching this one's stdout.
    let log = mars_home()
        .map(|d| d.join("serve-agent.log"))
        .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
    cmd.stdin(std::process::Stdio::null());
    match log {
        Some(f) => {
            let f2 = f.try_clone().ok();
            cmd.stdout(f);
            match f2 {
                Some(f2) => { cmd.stderr(f2); }
                None => { cmd.stderr(std::process::Stdio::null()); }
            }
        }
        None => { cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()); }
    }
    crate::sys::daemon::detach(&mut cmd);
    let _ = cmd.spawn();
}

/// Ask the running bridge to stop, so the next one starts on the binary that is on disk now.
///
/// The pid file is written by the bridge itself; a bridge that died without cleaning up leaves a
/// stale one, which is why this verifies the port went quiet rather than trusting the signal.
/// Whoever is actually listening on the bridge port, asked of the OS rather than remembered.
///
/// `serve.pid` is a cached copy of a process identity, and it goes stale. Found in the wild holding
/// 95203 while the live bridge was 94100: `mars reboot` signalled a pid that no longer meant
/// anything, reported success, and left a four-hour-old bridge serving the previous binary — which
/// is the precise failure the reboot exists to prevent, wearing the appearance of having worked.
///
/// The port is the bridge's real identity: exactly one process can hold it, and that process IS the
/// bridge by definition. The pid file stays as a fallback for a host with no `lsof`.
fn bridge_pids() -> Vec<i32> {
    std::process::Command::new("lsof")
        .args(["-ti", &format!("tcp:{}", bridge_port()), "-sTCP:LISTEN"])
        .output()
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.trim().parse::<i32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

pub fn stop_bridge() -> bool {
    let Some(d) = mars_home() else { return false };
    let pid_file = d.join("serve.pid");
    let recorded = std::fs::read_to_string(&pid_file)
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok());
    // The listener first, the remembered pid only if the OS told us nothing. Signalling both is
    // deliberate: a bridge mid-restart may hold the port under a pid the file has not caught up to.
    let mut pids = bridge_pids();
    if let Some(p) = recorded {
        if !pids.contains(&p) {
            pids.push(p);
        }
    }
    if pids.is_empty() {
        return false;
    }
    for pid in pids {
    #[cfg(unix)]
    unsafe {
        // The process GROUP, not just the bridge. The bridge spawns ngrok as a child, and ngrok's
        // free tier allows exactly one agent session — so an orphaned one holds that slot and
        // every replacement bridge times out waiting for a tunnel it can never be given. Signalling
        // the pid alone did precisely that: the bridge died, ngrok did not, and the session's
        // fresh bridge could not start.
        //
        // `ensure_bridge` spawns it detached, which makes it a group leader, so the negative pid
        // reaches ngrok too. Fall back to the bare pid if the group is gone.
        if libc::kill(-pid, libc::SIGTERM) != 0 {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    }
    for _ in 0..30 {
        if !bridge_listening() {
            let _ = std::fs::remove_file(&pid_file);
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// What a session needs in order to come back as itself.
///
/// A daemon owns its PTYs, so restarting it kills every process in every pane — nothing can save
/// those. What CAN be saved is the shape: which workspaces existed, where each was rooted, and
/// which were running a coding agent whose conversation is resumable.
///
/// Stored rather than derived, for the same reason the archive is: the live state it describes
/// stops existing at exactly the moment somebody wants it back. Written on the manager's tick, so
/// a manifest is always on disk whether the daemon exits cleanly or is killed outright — waiting
/// for a graceful shutdown to write it would mean a wedged daemon, the one you most want to
/// reboot, is the one that comes back empty.
pub fn restore_path(name: &str) -> Option<std::path::PathBuf> {
    crate::manager::existing_session_dir_pub(name).map(|d| d.join("restore.json"))
}

/// Did the process now holding `pid` write this session file? Compares start times: the file has
/// its writer's as `ps` prints it in UTC, or as clock ticks where Claude Code read `/proc`.
fn wrote_by(pid: i32, file: &serde_json::Value) -> bool {
    let Some(want) = file["procStart"].as_str().filter(|s| !s.is_empty()) else { return false };
    if file["pid"].as_i64() != Some(pid as i64) {
        return false;
    }
    static KNOWN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<(i32, String), bool>>> =
        std::sync::LazyLock::new(Default::default);
    let key = (pid, want.to_string());
    if let Some(known) = KNOWN.lock().ok().and_then(|k| k.get(&key).copied()) {
        return known;
    }
    let words = |s: &str| s.split_whitespace().map(str::to_string).collect::<Vec<_>>();
    let ps = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    // Field 22 of the stat line; the name in field 2 may hold spaces, so count from its bracket.
    let ticks = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(')')?.1.split_whitespace().nth(19).map(str::to_string));
    let same = words(&ps) == words(want) || ticks.as_deref() == Some(want);
    if let Ok(mut k) = KNOWN.lock() {
        k.insert(key, same);
    }
    same
}

/// The conversation a terminal is showing, from Claude Code's own live records.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub chat: String,
    /// Where Claude runs, which is where `--resume` finds it. Not always where the terminal opened.
    pub cwd: String,
    /// `idle`, `busy`, and a few it adds over time.
    pub status: String,
}

/// `link`'s answer for any other program.
pub const NOT_CLAUDE: &str = "Claude is not running here";

/// Which conversation is the `claude` at `pid` showing? The one place that decides, for the board,
/// the phone and restart alike. It follows ids and never searches: an `Err` says why there is no
/// answer, and every caller must treat that as "ask", not as leave to guess.
///
/// `picked` is what a person said it shows. It holds only while Claude has that conversation on a
/// screen, so it lapses by itself when the terminal moves on.
pub fn link(pid: i32, pane_cwd: &str, picked: Option<&str>) -> std::result::Result<Link, &'static str> {
    let dir = records_dir().ok_or("No home folder")?;
    link_in(&dir, pid, pane_cwd, picked, || {
        let ps = std::process::Command::new("ps").args(["-o", "command=", "-p", &pid.to_string()]).output();
        ps.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
    })
}

fn records_dir() -> Option<std::path::PathBuf> {
    Some(crate::sys::paths::home_dir()?.join(".claude").join("sessions"))
}

fn record(p: std::path::PathBuf) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

fn records(dir: &std::path::Path) -> impl Iterator<Item = serde_json::Value> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| record(e.path()))
}

/// A pid is reused, so a record left behind by a dead process can answer for a live one. Its
/// writer's start time settles that.
fn live(v: &serde_json::Value) -> bool {
    v["pid"].as_i64().is_some_and(|p| wrote_by(p as i32, v))
}

fn on_screen(v: &serde_json::Value) -> bool {
    v["parkedJobId"].is_null() && v["unwatched"].as_bool() != Some(true)
}

/// Every conversation Claude is running, and whether a terminal is showing it.
pub fn running() -> std::collections::HashMap<String, bool> {
    let all = records_dir().map(|d| records(&d).filter(live).collect::<Vec<_>>()).unwrap_or_default();
    // A window that sent its conversation away still names it. That copy is not running.
    all.iter()
        .filter(|v| v["parkedJobId"].is_null())
        .filter_map(|v| Some((v["sessionId"].as_str()?.to_string(), on_screen(v))))
        .collect()
}

/// The folder of every Claude running on this machine.
pub fn claude_folders() -> Vec<String> {
    records_dir()
        .map(|d| records(&d).filter(live).filter(|v| v["parkedJobId"].is_null()).collect::<Vec<_>>())
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v["cwd"].as_str().map(str::to_string))
        .collect()
}

/// Where the Claude at `pid` runs, when it says. It can say this and not which conversation.
pub fn claude_cwd(pid: i32) -> Option<String> {
    let v = record(records_dir()?.join(format!("{pid}.json"))).filter(live)?;
    Some(v["cwd"].as_str()?.to_string())
}

pub(crate) fn link_in(
    dir: &std::path::Path,
    pid: i32,
    pane_cwd: &str,
    picked: Option<&str>,
    command: impl FnOnce() -> String,
) -> std::result::Result<Link, &'static str> {
    // The folder is only for a Claude too old to record when it started.
    let ours = |v: &serde_json::Value| match v["procStart"].as_str() {
        Some(_) => live(v),
        None => v["cwd"].as_str().is_some_and(|c| c.trim_end_matches('/') == pane_cwd.trim_end_matches('/')),
    };
    let window = record(dir.join(format!("{pid}.json"))).filter(|v| v["pid"].as_i64() == Some(pid as i64) && ours(v));
    if let Some(chat) = picked {
        // Only a background conversation: any other belongs to the terminal it runs in.
        let is = |v: &serde_json::Value| v["sessionId"].as_str() == Some(chat) && v["jobId"].is_string();
        if let Some(v) = records(dir).find(|v| is(v) && on_screen(v) && live(v)) {
            return link_of_record(&v);
        }
    }
    // A conversation sent to the background runs in another process, under a job id. The window that
    // sent it keeps its own, now stale, conversation and names the job. `claude attach <job>` writes
    // no record at all, and its command line names the job; it becomes `claude agents` on leaving.
    let job = match &window {
        Some(w) => w["parkedJobId"].as_str().map(str::to_string),
        None => {
            let line = command();
            let words: Vec<&str> = line.split_whitespace().collect();
            match words[..] {
                [p, "attach", job, ..] if crate::terminal::Term::command_name(p) == "claude" => Some(job.to_string()),
                [p, ..] if crate::terminal::Term::command_name(p) == "claude" => {
                    return Err("Claude has not said which conversation this is")
                }
                _ => return Err(NOT_CLAUDE),
            }
        }
    };
    let found = match job {
        None => window,
        Some(job) => {
            let shown = records(dir)
                .find(|v| v["jobId"].as_str() == Some(job.as_str()) && ours(v))
                .ok_or("Its background conversation is not running")?;
            // The window names what it SENT to the background, not what it shows now: open another
            // conversation there and the name stays. Claude marks one no terminal is showing.
            if !on_screen(&shown) {
                return Err("Its background conversation is not the one on screen");
            }
            Some(shown)
        }
    };
    link_of_record(&found.unwrap_or_default())
}

fn link_of_record(v: &serde_json::Value) -> std::result::Result<Link, &'static str> {
    let text = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let link = Link { chat: text("sessionId"), cwd: text("cwd"), status: text("status") };
    if valid_chat_id(&link.chat) { Ok(link) } else { Err("Claude has not said which conversation this is") }
}

/// The session's shape right now: one entry per visible terminal workspace, in tab order.
///
/// One function because there are two moments it is wanted — the manager's tick, and the
/// instant the shape changes — and two copies of "what counts as a workspace worth restoring"
/// would drift apart the first time one of them learned something new.
fn restore_shape(app: &App) -> Vec<RestoredPane> {
    app
        .tabs
        .iter()
        .filter(|t| !t.hidden)
        .filter_map(|t| {
            let pid = t.focused_pane;
            let crate::pane::PaneContent::Terminal(tid) =
                app.panes.get(&pid)?.content else { return None };
            let term = app.terms.get(&tid)?;
            let mut cwd = term.spawn_cwd.as_ref()?.display().to_string();
            // Was a coding agent running here? Ask the process table for the pane's
            // foreground command — `last_command` only knows what MARS typed, so a
            // `claude` the engineer started by hand is invisible to it.
            let agent = term.foreground_command().as_deref() == Some("claude");
            // The conversation id, while the process is still alive to be asked. After
            // the reboot there is nothing left to ask.
            let link = app.link_of(term).ok().filter(|_| agent);
            // Reopen where Claude ran. `--resume` looks a conversation up by folder, so the terminal's
            // own folder finds nothing after `cd project && claude`.
            if let Some(l) = link.as_ref().filter(|l| std::path::Path::new(&l.cwd).is_dir()) {
                cwd = l.cwd.clone();
            }
            let chat = link.map(|l| l.chat);
            // Only a name a PERSON set. `settle()` marks a tab as manually named —
            // the same flag that stops auto-naming from overwriting it here — so the
            // two agree about what "named" means instead of guessing from the string.
            let named = app.tab_manually_named(t.id);
            let name = named.then(|| t.name.clone()).filter(|n| !n.is_empty());
            Some(RestoredPane { wid: term.wid.clone(), cwd, agent, chat, name })
        })
        .collect()
}

/// Write the session's shape down, unless a restore is still using the last one.
fn save_shape(app: &mut App) {
    let shape = restore_shape(app);
    // Back means its conversation is known again, not only that something called `claude` runs.
    let back = shape.iter().filter(|p| p.chat.is_some()).count();
    if !restore_hold(&mut app.restore_promise, back, crate::worklog::now_secs()) {
        if let Some(n) = app.session_name.as_deref() {
            write_restore(n, &shape);
        }
    }
}

/// Whether the restore manifest is still read-only: a reboot promised `want` agent panes and
/// they are not all observed running yet. Releases — permanently, by clearing the promise —
/// the moment reality catches up OR the deadline passes: a restore that genuinely failed must
/// not shadow the live truth forever, only long enough that a crash mid-restore cannot replace
/// the manifest being restored with a degraded copy of the attempt.
pub fn restore_hold(promise: &mut Option<(usize, u64)>, agents_now: usize, now: u64) -> bool {
    if let Some((want, deadline)) = *promise {
        if agents_now >= want || now >= deadline {
            *promise = None;
        }
    }
    promise.is_some()
}

/// One workspace as the manifest remembers it.
///
/// A struct rather than a tuple because it grew a fourth field whose whole point is that it is NOT
/// interchangeable with the others: `wid` is the durable identity, and an anonymous `String` in
/// position 0 next to another `String` is how the wrong one gets passed.
#[derive(Clone, Debug, PartialEq)]
pub struct RestoredPane {
    /// Durable workspace id. Empty for a manifest written before ids existed.
    pub wid: String,
    /// The workspace's NAME, when a person chose it.
    ///
    /// It was never written down. A rename — from the Rover UI, from the desk, from anywhere —
    /// changed `Tab::name` in memory and nothing else, so every name a person picked was lost on
    /// the next reboot and the workspace came back auto-named after its directory. The rename
    /// looked like it worked, which is why this survived: the failure is invisible until the
    /// reboot, and by then it reads as "the reboot renamed things" rather than as a rename that
    /// was never saved.
    ///
    /// `None` means auto-named, and stays auto-named — restoring a generated name would freeze a
    /// label that is supposed to follow what the pane is doing.
    pub name: Option<String>,
    pub cwd: String,
    pub agent: bool,
    pub chat: Option<String>,
}

/// Snapshot the session's shape: one entry per workspace, in tab order.
pub fn write_restore(name: &str, panes: &[RestoredPane]) {
    let Some(p) = restore_path(name) else { return };
    let body = serde_json::json!({
        "at_ts": crate::worklog::now_secs(),
        "panes": panes.iter().map(|p| serde_json::json!({
            "wid": p.wid, "cwd": p.cwd, "agent": p.agent, "chat": p.chat, "name": p.name,
        })).collect::<Vec<_>>(),
    });
    if let Ok(t) = serde_json::to_string_pretty(&body) {
        let _ = std::fs::write(p, t);
    }
}

/// Is this a conversation id, or is it a payload wearing one?
///
/// The restored id is interpolated into `claude --resume {id}\r` and TYPED INTO A LIVE SHELL, so
/// a `chat` field containing a carriage return is arbitrary shell on the next reboot. That is not
/// hypothetical: the manager agent runs `acceptEdits` over `~/.mars/sessions` with nobody at the
/// keyboard, and it reads pane output that any program on the host can write — so "text on a
/// screen" reaches this string without a human ever reviewing it, and `mars reboot` then types
/// it. The human confirms the reboot, never the payload.
///
/// Claude Code ids are UUIDs. Anything else is refused rather than sanitized: a real id has no
/// reason to hold a space, a quote, or a control character, so there is nothing to preserve by
/// escaping and everything to lose by getting the escaping subtly wrong.
pub fn valid_chat_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// What this session is called NOW, given a name that may be its birth name.
///
/// `MARS_SESSION` is set once, when the daemon starts, and holds the session's directory id — so
/// it keeps saying `0` long after the session was renamed to `mars-dev`. Anything that echoes it
/// reports a name that appears in no listing and resolves to no socket, which reads as "my session
/// is called 0" and makes a rename to its own current name look like it did nothing.
///
/// The directory is the durable identity and the name is the label: correct for storage, wrong for
/// display. Translate at the seam where a human will read it.
pub fn live_session_name(v: &str) -> String {
    if socket_path(v).map(|p| p.exists()).unwrap_or(false) {
        return v.to_string();
    }
    session_name_for_dir(v).unwrap_or_else(|| v.to_string())
}

/// How one restored pane should bring its agent back.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum AgentStart {
    /// The conversation is known by id — the only outcome that restores the RIGHT one.
    Resume(String),
    /// A shell, and no agent line at all.
    Bare,
}

/// Decide, for the whole manifest at once, how each agent pane comes back.
///
/// By id or not at all. `claude --continue` reopens the most recent conversation in a folder, which
/// is the right one only by luck, and a wrong conversation looks exactly like a right one. A bare
/// shell is obviously empty.
pub fn restore_plan(panes: &[RestoredPane]) -> Vec<AgentStart> {
    let mut claimed: Vec<&str> = Vec::new();
    panes
        .iter()
        .map(|p| match p.chat.as_deref().filter(|s| p.agent && valid_chat_id(s)) {
            // An id can be recorded against two panes. The first keeps it: resuming both would open
            // one thread twice.
            Some(id) if !claimed.contains(&id) => {
                claimed.push(id);
                AgentStart::Resume(id.to_string())
            }
            _ => AgentStart::Bare,
        })
        .collect()
}

pub fn read_restore(name: &str) -> Vec<RestoredPane> {
    let Some(p) = restore_path(name) else { return Vec::new() };
    let Ok(txt) = std::fs::read_to_string(p) else { return Vec::new() };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { return Vec::new() };
    let mut seen: Vec<String> = Vec::new();
    v["panes"].as_array().map(|a| {
        a.iter().filter_map(|p| {
            let cwd = p["cwd"].as_str()?.to_string();
            let name = p["name"].as_str().map(str::to_string).filter(|n| !n.is_empty());
            (!cwd.is_empty()).then(|| RestoredPane {
                name,
                // A manifest written before ids existed has none. Empty means "mint a fresh one",
                // which loses that workspace's history exactly once and never again — the same
                // trade `restore.json` itself already makes for pre-feature sessions.
                wid: {
                    // Repair a manifest that carries the same id twice. An earlier build minted
                    // `<secs>-<dir>`, which collided whenever a reboot restored two workspaces
                    // into one directory in one second — and a duplicate id is worse than none,
                    // because both workspaces then answer to the same files. The first claimant
                    // keeps it; the rest come back blank and mint fresh, losing their history
                    // once rather than sharing somebody else's for good.
                    let w = p["wid"].as_str().unwrap_or_default().to_string();
                    if w.is_empty() || seen.contains(&w) {
                        if !w.is_empty() {
                            debug_log(&format!("[restore] duplicate workspace id {w:?} — minting a fresh one"));
                        }
                        String::new()
                    } else {
                        seen.push(w.clone());
                        w
                    }
                },
                cwd,
                agent: p["agent"].as_bool().unwrap_or(false),
                // A rejected id is no id: that pane comes back as a shell.
                chat: p["chat"].as_str().filter(|s| {
                    let ok = valid_chat_id(s);
                    if !ok {
                        debug_log(&format!("[restore] refused a chat id that is not one: {s:?}"));
                    }
                    ok
                }).map(String::from),
            })
        }).collect()
    }).unwrap_or_default()
}

/// `mars reboot [name]` — bring a session back on the binary that is on disk NOW.
///
/// The whole point is that the caller is not the thing being restarted. A daemon cannot restart
/// itself (it is the process going away) and the bridge must not try (it is the phone's only way
/// back, and a bridge inside the blast radius turns a failed reboot into a lost machine). So this
/// runs as its own short-lived process, and both of those keep serving.
pub fn reboot_main(name_arg: Option<String>) -> Result<()> {
    let name = match name_arg {
        Some(n) => n,
        // Typed bare right after an install, `reboot` was taken to mean whichever session had a
        // client attached: it restarted that one, left every other session on the old code, and
        // each of those went on refusing `mars attach` with a version mismatch. When anything is
        // behind, bring all of it across — typing `reboot` is the press `upgrade --yes` asks for.
        None if stale_sessions().iter().any(|(_, behind)| *behind) => return upgrade_main(true),
        None => attached_session()
            .ok_or_else(|| anyhow!("no attached session — name one: mars reboot <name>"))?,
    };
    // Reboot RESTARTS a running session; it must never quietly create one. Skipping the kill for
    // a name with no live socket and spawning anyway looks like success and is not: asked to
    // reboot `0` — a session since renamed — it left the real daemon untouched and started a
    // second session beside it. The board then shows two, neither of them what was asked for.
    if crate::sys::control::probe(&socket_path(&name)?) != crate::sys::control::Probe::Live {
        let live: Vec<String> = list_sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, alive, _)| *alive)
            .map(|(n, _, _)| n)
            .collect();
        anyhow::bail!(
            "no live session '{name}' — reboot restarts a running session, it does not create \
             one.\nlive: {}",
            if live.is_empty() { "(none)".into() } else { live.join(", ") }
        );
    }
    // The bridge goes too — but ONLY when this session is the paired one. It is a separate
    // process running its own copy of the code, so leaving it up would upgrade the worker and
    // silently keep serving the phone from yesterday's build; the new daemon starts a fresh one
    // on boot, so for the paired session this is a replacement rather than a loss. For any OTHER
    // session it was pure loss: `ensure_bridge` on the rebooted daemon would see "somebody
    // else's phone" and start nothing, so rebooting an unpaired session cut the phone off and
    // printed a promise nobody was going to keep.
    let this_dir = crate::manager::existing_session_dir_pub(&name)
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().to_string()));
    if this_dir.as_deref() == paired_session().as_deref() && this_dir.is_some() {
        if stop_bridge() {
            println!("  bridge stopped — the new session will start one");
        }
    }
    // Graceful: the daemon flushes its state and removes its own socket. kill_main already waits
    // for the socket to disappear, which is the only reliable "it is really gone".
    // The old daemon takes its birth record with it; the same session must keep its place.
    let born = session_born(&name);
    kill_main(&name)?;
    // The new daemon restores its own workspaces from this manifest at boot — see the
    // MARS_OPEN_TERMINAL branch in `server_main`. Read only to say what is about to happen,
    // and after the old one is gone, because it saves the layout on its way out.
    let panes = read_restore(&name);
    if panes.is_empty() {
        println!(
            "rebooting '{name}' — no saved layout, so it comes back as a bare shell.\n\
             (A session started before this feature has no manifest; the next reboot will have one.)"
        );
    } else {
        // Say which agents come back as THEMSELVES and which do not. The failure this reports is
        // silent by nature: a pane that resumes the wrong conversation looks identical to one
        // that resumed the right one, and is noticed only when somebody reads it and finds
        // somebody else's work.
        let plan = restore_plan(&panes);
        let exact = plan.iter().filter(|s| matches!(s, AgentStart::Resume(_))).count();
        let dropped = panes.iter().zip(plan.iter())
            .filter(|(p, s)| p.agent && **s == AgentStart::Bare)
            .count();
        println!("rebooting '{name}' — {} workspace(s) to restore", panes.len());
        if exact > 0 {
            println!("  {exact} agent(s) resume their exact conversation");
        }
        if dropped > 0 {
            println!(
                "  {dropped} agent(s) come back as a plain shell: Mars has no conversation recorded \
                 for them, or another\n  workspace is reopening it. Find theirs with `claude --resume`."
            );
        }
    }
    spawn_daemon(&name, None)?;
    if let Some(ts) = born {
        set_session_born(&name, ts);
    }
    println!("'{name}' is back on {}", env!("CARGO_PKG_VERSION"));
    Ok(())
}

/// Start a session's daemon and wait for its socket, without attaching a client.
///
/// Factored out of `session_main` so a reboot can bring a session back up from a process that is
/// NOT going to attach to it — the phone has no terminal to hand over to.
///
/// `std::env::current_exe()` is what makes a reboot pick up a new build: the caller is whichever
/// `mars` binary is on disk now, so the daemon it spawns is that one and not the one that has been
/// running since yesterday.
pub fn spawn_daemon(name: &str, file: Option<String>) -> Result<()> {
    let path = socket_path(name)?;
    let _ = std::fs::remove_file(&path);
    if session_born(name).is_none() {
        set_session_born(name, crate::worklog::now_secs());
    }
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    isolate_session_daemon_env(&mut cmd);
    cmd.arg("--server").arg(name);
    if let Some(f) = &file {
        cmd.arg(f);
    }
    let log = state_dir()
        .map(|d| d.join(format!("{name}.log")))
        .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
    cmd.env("RUST_BACKTRACE", "1");
    if file.is_none() {
        cmd.env("MARS_OPEN_TERMINAL", "1");
    }
    cmd.stdin(std::process::Stdio::null());
    match log {
        Some(f) => {
            let f2 = f.try_clone().ok();
            cmd.stdout(f);
            match f2 {
                Some(f2) => { cmd.stderr(f2); }
                None => { cmd.stderr(std::process::Stdio::null()); }
            }
        }
        None => {
            cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        }
    }
    crate::sys::daemon::detach(&mut cmd);
    cmd.spawn()?;
    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(50));
        if crate::sys::control::probe(&path) == crate::sys::control::Probe::Live {
            return Ok(());
        }
    }
    Err(anyhow!("session daemon for '{name}' did not start"))
}

pub fn session_main(name: &str, file: Option<String>) -> Result<()> {
    crate::broker::ensure_broker(); // auto-start the key broker so every session reaches the LLM
    let path = socket_path(name)?;
    match crate::sys::control::probe(&path) {
        crate::sys::control::Probe::Indeterminate => {
            anyhow::bail!(
                "session '{name}' has an incompatible or busy control endpoint; \
                 stop its old daemon or run `mars killall`"
            );
        }
        crate::sys::control::Probe::Dead => {
            set_session_born(name, crate::worklog::now_secs());
            spawn_daemon(name, file.clone())?;
        }
        crate::sys::control::Probe::Live => {}
    }
    client_main(name)
}

/// `mars attach [name]` / `--resume`: reattach (most recent if unnamed).

// ── One link, three doors ────────────────────────────────────────────────────

/// What a pairing link carries. The PAGE half is discarded on purpose: a browser needs somewhere
/// to load, and a terminal needs none of it.
pub struct PairLink {
    pub endpoint: String,
    pub id: String,
    pub token: String,
    pub session: String,
}

/// Read the fragment and ignore the page.
///
/// "One URL for all three doors" never required teaching the terminal to be a browser. Both browser
/// doors — pasting, scanning — need somewhere to load; the terminal needs `h`, `id`, `t` and `s`
/// and nothing else at all. So this is a parser, not a port.
pub fn parse_pair_link(raw: &str) -> Option<PairLink> {
    let raw = raw.trim();
    let frag = raw.split_once('#').map(|(_, f)| f)?;
    let mut endpoint = None;
    let mut id = None;
    let mut token = None;
    let mut session = None;
    for pair in frag.split('&') {
        let Some((k, v)) = pair.split_once('=') else { continue };
        match k {
            "h" => endpoint = Some(v.to_string()),
            "id" => id = Some(v.to_string()),
            "t" => token = Some(v.to_string()),
            "s" => session = Some(v.to_string()),
            _ => {}
        }
    }
    Some(PairLink {
        endpoint: endpoint?,
        id: id?,
        token: token?,
        session: session.unwrap_or_else(|| "session".into()),
    })
}

/// Does this link name a session running on THIS machine, right now?
///
/// BOTH CONDITIONS, NEVER EITHER. The id must name this machine *and* a live socket must confirm
/// the session is actually here. Two machines can each hold a session called `mars-dev`, so
/// matching on the name alone would attach you to your own copy of somebody else's link — a silent
/// wrong target, which is worse than a refusal because it looks like success. And matching on the
/// id alone would attach to a session that has since ended.
fn link_is_local(link: &PairLink) -> bool {
    if link.id != daemon_fingerprint(&link.session) {
        return false;
    }
    let Ok(path) = socket_path(&link.session) else { return false };
    // `Live` only. `Indeterminate` is a socket file whose owner could not be confirmed, and
    // treating "probably" as "yes" here is the silent-wrong-target case this whole check exists to
    // prevent — a refusal a person can act on beats an attach to something unverified.
    crate::sys::control::probe(&path) == crate::sys::control::Probe::Live
}

/// `mars attach '<url>'` — and the reason the quotes are in the printed link.
///
/// THE SHELL EATS THE LINK. `&` backgrounds and `#` starts a comment, so an unquoted paste is not
/// merely wrong: it is silently truncated at the first ampersand and the fragment never arrives.
/// Worse, session names reject `/` and `:`, so what came back was "bad session name" — an error
/// about entirely the wrong thing. Naming that is most of the value here.
pub fn attach_link(raw: &str) -> Result<()> {
    let raw = raw.trim();
    let Some(link) = parse_pair_link(raw) else {
        // URL-SHAPED BUT NO FRAGMENT is the signature of a shell that ate it, and it deserves the
        // remedy rather than a diagnosis.
        if raw.starts_with("http://") || raw.starts_with("https://") || raw.contains("://") {
            return Err(anyhow!(
                "that link lost its `#…` — your shell ate it.\n  \
                 `&` backgrounds and `#` starts a comment, so the credentials never arrived.\n  \
                 Wrap it in single quotes:  mars attach '<link>'\n  \
                 or keep it out of your history entirely:  pbpaste | mars attach -"
            ));
        }
        return Err(anyhow!("that does not look like a Rover link — it contains `#h=` and a token"));
    };

    if link_is_local(&link) {
        // No bridge, no tunnel, no token. The socket is right there.
        return client_main(&link.session);
    }

    // TWO DIFFERENT PROBLEMS, TWO DIFFERENT ANSWERS. "Wrong machine" and "right machine, session
    // not running" have nothing in common except that neither attached, and an error that offers
    // the tunnel remedy to somebody whose session simply is not started is noise at the moment
    // they most need signal.
    if link.id == daemon_fingerprint(&link.session) {
        return Err(anyhow!(
            "that link is for this machine, but `{}` is not running.\n  \
             `mars ls` shows what is; `mars new {}` starts it.",
            link.session,
            link.session
        ));
    }
    Err(anyhow!(
        "that link is for another machine — this one is `{}`, the link names `{}`.\n  \
         Attaching across machines from the terminal is not built yet. Open it in a browser:\n  \
         {}",
        machine_id(),
        link.id,
        raw
    ))
}

pub fn resume_main(name: Option<String>) -> Result<()> {
    let alive: Vec<String> = list_sessions()?
        .into_iter()
        .filter(|(_, a, _)| *a)
        .map(|(n, _, _)| n)
        .collect();
    if let Some(n) = name {
        return client_main(&attach_target(&n, &alive));
    }
    match alive.len() {
        0 => Err(anyhow!("no running sessions — start one with: mars new <name>")),
        1 => client_main(&alive[0]),
        _ => {
            // Most recently touched socket wins.
            let mut best: Option<(std::time::SystemTime, String)> = None;
            for n in &alive {
                let mtime = std::fs::metadata(socket_path(n)?)?.modified()?;
                if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                    best = Some((mtime, n.clone()));
                }
            }
            client_main(&best.unwrap().1)
        }
    }
}

/// One row of `mars ls`: local daemon sessions and remote fleet hosts behind a
/// single shape, so rendering, ordinals, and the follow-up resolver are one
/// code path and the freshest known status flows through the same field for
/// both — a live probe for locals, the broker status push for remotes.
pub struct SessionEntry {
    /// Session name (local) or host name (remote).
    pub name: String,
    pub remote: bool,
    pub status: String,
    /// LLM-derived gloss of what the session is FOR (inferred mission, else the
    /// last work-journal verdict) — kept apart from `status` so liveness stays
    /// scannable and the prose gets its own column at the end of the table.
    pub summary: String,
    /// When the status was observed: `None` = right now (live local probe);
    /// `Some(ts)` = the last time the remote self-reported.
    pub as_of: Option<u64>,
    /// The command that gets you there (`mars attach x` / `mars ssh h`).
    pub connect: String,
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// Lifecycle noise that says nothing about the work: an interactive shell being
/// closed, a bare exit. These flooded the summary with "user quit" before the
/// auto-watch noise gate; filter them here too so the journal's legacy lines
/// (and any manual-watch lifecycle verdicts) never become the headline.
fn is_lifecycle_noise(verdict: &str) -> bool {
    let l = verdict.to_lowercase();
    [
        "user exited", "user quit", "shell exited", "shell closed", "user left",
        "terminal session closed", "exit command", "idle at prompt",
        "exited voluntarily", "exited terminal",
    ]
    .iter()
    .any(|m| l.contains(m))
}

/// Keep a verdict to its headline: model verdicts can ramble across clauses
/// ("done: shipped X; also touched Y; and auto-…"), which reads as noise in a
/// narrow column. Take the first clause and a sane width. Paths keep their dots
/// (we never cut on '.').
fn trim_verdict(v: &str) -> String {
    let head = v.split([';', '\n']).next().unwrap_or(v).trim();
    clip(head, 72)
}

/// What the session is FOR / what it needs — the useful glance, not a vague or
/// STALE distillation. Priority, all from cheap on-disk signals: (1) a recent
/// failure/block that needs you, (2) the goals captured at the last detach —
/// the concrete intent, (3) a recent inferred mission, (4) the freshest real
/// event — all age-gated, so a days-old line never masquerades as current.
/// (5) A deterministic floor so a live
/// session is never blank. Lifecycle noise and rambling verdicts never win.
pub fn session_summary(name: &str) -> String {
    // Anything older than this isn't "what's happening now"; it ages out of the
    // headline tiers and the floor (dir · cmd · ago) carries the honest staleness.
    const FRESH_SECS: u64 = 3 * 86_400;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let fresh = |ts: u64| now.saturating_sub(ts) < FRESH_SECS;
    let recent = crate::worklog::recent(name, 12);
    let meaningful = recent.iter().rev().find(|e| !is_lifecycle_noise(&e.verdict));
    // 1. A RECENT failure/block that needs you leads — the reason you'd scan the list.
    if let Some(e) = meaningful {
        let low = e.verdict.to_lowercase();
        if fresh(e.ts) && (e.failed || low.starts_with("blocked") || low.contains("failed")) {
            return format!("{} · {}", trim_verdict(&e.verdict), crate::worklog::ago(e.ts));
        }
    }
    // 2. The goals captured at the last detach — the clearest "what is this session
    //    for" — while still fresh. All of them, one per line (the renderer wraps
    //    each wide), so the ls table lays them out as a block, not a "+N more" tease.
    let goals = crate::worklog::load_goals(name);
    if !goals.is_empty() && crate::worklog::goals_as_of(name).map(fresh).unwrap_or(false) {
        return goals.iter().map(|g| format!("→ {}", clip(g, 72))).collect::<Vec<_>>().join("\n");
    }
    // 3. A recent inferred mission — age-gated so a days-old vague line doesn't
    //    masquerade as current state (the "basically useless" complaint).
    if let Some((mission, as_of)) = crate::worklog::load_mission(name) {
        if fresh(as_of) {
            return clip(&mission, 160);
        }
    }
    // 4. The freshest real event (a completed run, etc.) — while fresh.
    if let Some(e) = meaningful {
        if fresh(e.ts) {
            return format!("{} · {}", trim_verdict(&e.verdict), crate::worklog::ago(e.ts));
        }
    }
    // 5. Floor — a live session is NEVER blank, even with no model summary and
    //    only lifecycle noise in the journal. The freshest line of any kind still
    //    says where and when: the working directory and how long ago. This is the
    //    deterministic guarantee — it does not depend on any LLM call landing.
    if let Some(e) = recent.last() {
        let dir = std::path::Path::new(&e.cwd)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("session");
        let what = e.command.as_deref().map(|c| clip(c, 48)).unwrap_or_else(|| "active".into());
        return format!("{dir} · {what} · {}", crate::worklog::ago(e.ts));
    }
    "active — nothing logged yet".to_string()
}

/// Greedy word-wrap to `width` columns; words longer than a line are
/// hard-split rather than overflowing. Empty input → no lines.
pub fn wrap_text(s: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut len = 0;
    for word in s.split_whitespace() {
        let chars: Vec<char> = word.chars().collect();
        for piece in chars.chunks(width) {
            if len > 0 && len + 1 + piece.len() > width {
                lines.push(std::mem::take(&mut cur));
                len = 0;
            }
            if len > 0 {
                cur.push(' ');
                len += 1;
            }
            cur.extend(piece);
            len += piece.len();
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Everything `mars ls` knows about, locals first. The single access path for
/// both kinds — callers never touch `list_sessions`/`fleet_load` shapes.
pub fn all_sessions() -> Result<Vec<SessionEntry>> {
    let mut out = Vec::new();
    for (name, alive, attached) in list_sessions()? {
        let status = match (alive, attached) {
            (true, true) => "attached",
            (true, false) => "detached",
            (false, _) => "dead (cleaned up)",
        }
        .to_string();
        let summary = if alive { session_summary(&name) } else { String::new() };
        out.push(SessionEntry {
            connect: format!("mars attach {name}"),
            name,
            remote: false,
            status,
            summary,
            as_of: None,
        });
    }
    for e in crate::fleet::fleet_load() {
        let mut status = e.last_status.clone().unwrap_or_else(|| "seen".to_string());
        if let Some(s) = &e.session {
            status = format!("{status} · session {s}");
        }
        out.push(SessionEntry {
            connect: format!("mars ssh {}", e.host),
            name: e.host,
            remote: true,
            status,
            summary: String::new(),
            as_of: Some(e.as_of),
        });
    }
    Ok(out)
}

/// `mars ls` — one numbered table over local and remote alike; the follow-up
/// prompt resolves an ordinal/name to `attach` or `ssh` through the same list.
pub fn list_main(prompt: bool) -> Result<()> {
    let entries = all_sessions()?;
    if entries.is_empty() {
        println!("no sessions — start one with: mars new <name>, or reach a box with: mars ssh <host>");
        return Ok(());
    }
    println!(
        // The session column fits a whole generated name (at most 23: `crawler-outruns-glacier`).
        "  #  {:<23} {:<6} {:<18} {:<8} {}",
        "SESSION", "WHERE", "STATUS", "AS OF", "SUMMARY"
    );
    // Keep the columns tight so the summary gets real width. A summary that fits
    // sits inline; a longer one goes on its own full-width indented lines rather
    // than wrapping into a thin ragged column jammed against the screen edge.
    let cols = crossterm::terminal::size().map(|(w, _)| w as usize).unwrap_or(100).max(48);
    // A session started before the installed mars refuses to be attached by it. Listing it as a
    // plain "detached" sent people to `mars attach`, which is the one thing that cannot work.
    let behind: Vec<String> =
        stale_sessions().into_iter().filter(|(_, b)| *b).map(|(n, _)| n).collect();
    for (i, e) in entries.iter().enumerate() {
        let seen = match e.as_of {
            None => "now".to_string(),
            Some(t) => crate::worklog::ago(t),
        };
        let status = if !e.remote && behind.contains(&e.name) {
            format!("{} · behind", e.status)
        } else {
            e.status.clone()
        };
        let prefix = format!(
            "  {:<2} {:<23} {:<6} {:<18} {:<8} ",
            i + 1,
            clip(&e.name, 23),
            if e.remote { "remote" } else { "local" },
            clip(&status, 18),
            seen
        );
        let indent = prefix.chars().count();
        let first_width = cols.saturating_sub(indent);
        let one_line = !e.summary.contains('\n');
        if e.summary.is_empty() {
            println!("{}", prefix.trim_end());
        } else if one_line && e.summary.chars().count() <= first_width {
            println!("{prefix}{}", e.summary);
        } else {
            // Multi-line (a goal list) or too long for the row — give each line
            // the full width on its own indented line(s).
            println!("{}", prefix.trim_end());
            for seg in e.summary.split('\n') {
                for l in wrap_text(seg, cols.saturating_sub(6)) {
                    println!("      {l}");
                }
            }
        }
    }
    if !behind.is_empty() {
        println!(
            "\nbehind: started before the installed mars, so it cannot attach to them.\n\
             `mars reboot` restarts just those (workspaces restored, agents resumed)."
        );
    }

    // Interactive follow-up: an ordinal or (prefix of a) name attaches a local
    // session or sshes to a remote host — same resolver over the same list.
    // Skipped by --no-prompt or when stdin isn't a TTY (scripts).
    let is_tty = crate::sys::tty::is_stdin_tty();
    if prompt && is_tty {
        use std::io::Write;
        print!("\n→ open (number/name, Enter to skip): ");
        io::stdout().flush().ok();
        let mut line = String::new();
        if io::stdin().read_line(&mut line).is_ok() {
            let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
            if let Some(name) = crate::fleet::resolve_target(&names, &line) {
                let e = entries.iter().find(|e| e.name == name).unwrap();
                return if e.remote {
                    crate::broker::ssh_main(e.name.clone(), Vec::new())
                } else {
                    client_main(&e.name)
                };
            }
        }
    }
    Ok(())
}

/// Open a file as a new tab in a running session (nested `mars <file>`).
/// Relative paths resolve against the caller's cwd (the shell's), so the file
/// opens correctly even though the daemon has a different working directory.
pub fn open_in_session(name: &str, path: &str) -> Result<()> {
    let sock = socket_path(name)?;
    let stream = crate::sys::control::connect(&sock)
        .map_err(|_| anyhow!("session '{name}' is not running"))?;
    let p = std::path::Path::new(path);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()?.join(p)
    };
    let mut w = stream.try_clone()?;
    write_frame(&mut w, &ClientFrame::Open { path: abs.to_string_lossy().to_string() })?;
    Ok(())
}

/// `mars rename <old> <new>`: rename a running session from outside.
pub fn rename_main(old: &str, new: &str) -> Result<()> {
    let new_path = socket_path(new)?; // validates the name
    if new_path.exists() {
        return Err(anyhow!("session '{new}' already exists"));
    }
    let old_path = socket_path(old)?;
    let stream = crate::sys::control::connect(&old_path)
        .map_err(|_| anyhow!("no live session '{old}' — see: mars ls"))?;
    let mut w = stream.try_clone()?;
    write_frame(&mut w, &ClientFrame::Rename { to: new.to_string() })?;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(50));
        if new_path.exists() && !old_path.exists() {
            println!("session '{old}' renamed to '{new}'");
            return Ok(());
        }
    }
    Err(anyhow!("rename did not complete — see: mars ls"))
}

/// `mars killall`: the reset button. End EVERY live session daemon (each
/// autosaves first), and with `force` (the CLI path) also put down anything
/// that didn't answer its socket, shut down lingering ssh ControlMasters and
/// the key broker, and sweep the stale sockets they leave behind. Agentic
/// memory (cmd_memory, worklog, mission, denylist, fleet) is untouched, and
/// no new session is started. `force: false` is for the selfcheck, whose
/// runtime-dir isolation a process-wide kill sweep would not respect.
pub fn killall_main(force: bool) -> Result<()> {
    let mut ended = 0;
    for (name, alive, _) in list_sessions()? {
        if alive {
            let _ = kill_main(&name); // graceful: autosave, then exit
            ended += 1;
        }
    }
    if !force {
        if ended == 0 {
            println!("no live sessions to kill");
        }
        return Ok(());
    }
    // Anything still standing didn't answer its socket — put it down hard.
    // Windows intentionally treats this reset command as permission to stop
    // every other mars.exe; Unix retains its targeted daemon sweep.
    crate::sys::proc::kill_all_mars();
    // The capability-marked reverse forward uniquely identifies a Windows
    // handoff. Its ssh.exe child can outlive a force-killed Mars parent.
    crate::sys::proc::kill_matching("ssh -R /tmp/mars-auth-cap-");
    // Shut down Unix ControlMasters cleanly, then sweep their socket files —
    // a leftover master ambushes the next `mars ssh` with a broken pipe.
    #[cfg(feature = "ssh")]
    if let Some(dir) = crate::broker::broker_socket_path().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if !e.file_name().to_string_lossy().starts_with("cm-") {
                    continue;
                }
                let _ = crate::ssh::ssh_command()
                    .arg("-O").arg("exit")
                    .arg("-o").arg(format!("ControlPath={}", e.path().display()))
                    .arg("killall-sweep")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                let _ = std::fs::remove_file(e.path());
            }
        }
        let _ = std::fs::remove_file(dir.join("auth.sock")); // keyd is down
    }
    // Dead forwarded sockets in /tmp (this box may itself be someone's remote).
    let _ = crate::broker::find_live_auth_sock(std::path::Path::new("/tmp")); // probe = sweep dead ones
    // Leftover session sockets of force-killed daemons.
    if let Ok(entries) = std::fs::read_dir(socket_dir()?) {
        for e in entries.flatten() {
            if e.path().extension().and_then(|x| x.to_str()) == Some("sock") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    // The deliberate off-switch for the Rover bridge. Order matters: drop the enable flag
    // FIRST so the launchd agent won't relaunch, THEN stop the running bridge — the reverse
    // races supervision back up. Dropping the flag alone only stops *relaunching*; nothing
    // signals the live process, which is why a bridge could outlive repeated killalls.
    if let Some(home) = crate::sys::paths::home_dir() {
        let _ = std::fs::remove_file(home.join(".mars").join("serve.enabled"));
    }
    crate::sys::proc::kill_matching("mars serve");
    println!(
        "killall: {ended} session(s) ended gracefully; force-swept Mars processes, \
         the Rover bridge, ssh masters, and stale sockets. Memory files untouched."
    );
    Ok(())
}

/// `mars kill <name>`: terminate a session daemon (autosaves, then exits).
pub fn kill_main(name: &str) -> Result<()> {
    let path = socket_path(name)?;
    let stream = crate::sys::control::connect(&path)
        .map_err(|_| anyhow!("no live session '{name}' — see: mars ls"))?;
    let mut w = stream.try_clone()?;
    write_frame(&mut w, &ClientFrame::Kill)?;
    // Wait briefly for the socket to disappear (clean shutdown).
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(50));
        if !path.exists() {
            println!("session '{name}' ended");
            return Ok(());
        }
    }
    println!("kill sent to '{name}' (still shutting down)");
    Ok(())
}
