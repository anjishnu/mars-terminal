//! The Rover bridge — `mars serve` (WebSocket ⇄ session-socket pump) and `mars qr`
//! (in-terminal pairing QR). Gated behind the `web` feature so the base binary pays
//! nothing.
//!
//! Design (see `design_ideas/mobile-pwa-mvp.md`, `rover-brand.md`):
//!  - The bridge is a **second client of the existing session socket** — it reuses the
//!    same `ClientFrame`/`ServerFrame` protocol the desktop client speaks; the daemon
//!    is unchanged. Synchronous, thread-per-connection, matching the codebase.
//!  - **Scope of this scaffold:** it stands up the transport and bridges the *raw
//!    terminal* — daemon `Output` (ANSI) → WS `{t:"output"}` frames, and inbound
//!    keystrokes → the pane. That powers Rover's *peek* rung end-to-end. The
//!    **structured meaning channel** (JSON board/verdict/summary events the phone
//!    renders natively) is the next daemon-side step: the daemon must emit
//!    `bar_workspace_rows()`/`ShiftReport` as JSON. Until then the phone shows the peek
//!    rung against a live daemon and the semantic surfaces against the mock backend.
//!  - Transport is LAN http for the prototype (this file); a tunnel/Tailscale endpoint
//!    is the same bridge reached differently (the `Transport` seam is the deploy story).

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::session::{self, ClientFrame, ServerFrame};
use tungstenite::{accept, Error as WsError, Message};

// Not a const: `MARS_BRIDGE_PORT` lets a second bridge run beside a live one.
fn default_port() -> u16 { crate::session::bridge_port() }

/// Resolve the session to bridge: explicit arg → `$MARS_SESSION` → the first live one.
fn resolve_session(arg: Option<String>) -> Result<String> {
    if let Some(name) = arg {
        return Ok(name);
    }
    if let Ok(name) = std::env::var("MARS_SESSION") {
        if !name.is_empty() {
            // Through the directory: the variable holds the BIRTH name, which stops being the
            // session's name at the first rename. See `live_session_name`.
            return Ok(session::live_session_name(&name));
        }
    }
    // The ATTACHED session, not merely the first listed. Taking the first is how a bridge ended
    // up bound to a name whose daemon had no socket, then forwarded an empty board indefinitely —
    // which looks exactly like a broken phone app rather than a misdirected bridge.
    session::attached_session()
        .ok_or_else(|| anyhow!("no sessions found — start one with `mars` first"))
}

/// Best-effort LAN IP: the source address the OS would use to reach the internet.
/// No packet is actually sent (UDP connect just fixes the route).
fn lan_ip() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// 128-bit hex token from the OS CSPRNG (single-use pairing token, short-lived by policy).
/// 128 bits from the OS, or nothing.
///
/// This used to swallow both failures — the open and the read — leaving `buf` as sixteen zero
/// bytes and minting the token `00000000000000000000000000000000`, silently, while pairing
/// reported success. An attacker who can reach the tunnel tries that constant first.
///
/// There is no safe degraded mode for a secret, so the only honest failure is to refuse. Note the
/// asymmetry with everything else in this file: elsewhere a missing piece degrades to a smaller
/// feature, because the worst case is a duller product. Here the worst case is an open door.
fn mint_token() -> Result<String> {
    crate::session::mint_hex(16)
}

/// The current pairing token, persisted at `~/.mars/serve.token` so it survives a bridge restart
/// (a launchd relaunch keeps the same token → paired phones reconnect with no re-scan). It's what
/// the bridge validates each phone's `{t:"auth"}` frame against; `mars serve --reset` rotates it,
/// which refuses stale tokens and drops every connected phone.
/// What the bridge listens on.
///
/// Loopback only, until now — and `mars qr` has been advertising a LAN address the whole time.
/// The QR's entire purpose is a phone on the same wifi, so the feature could not work in the only
/// situation it exists for, and the tunnel-blocked message even recommends it as the fallback. A
/// capability that is advertised and unserved is worse than one that is absent.
///
/// So the bridge accepts from the network by default. What guards it is what has always guarded
/// it: a 128-bit token, compared in constant time, now refused out loud. That is the same posture
/// as the tunnel — which has been exposing this bridge to the entire internet — so binding to a
/// home LAN is a reduction in reach, not an increase.
///
/// `MARS_BRIDGE_LOOPBACK=1` restores loopback-only for anyone who wants it; `mars qr` then says
/// the QR cannot work rather than printing one that silently does not.
/// How many sessions this machine is running — for the sentence `--all` prints, so it states a
/// number rather than a promise.
/// WHAT THIS LINK SHARES, said on every screen that prints one.
///
/// The difference is one invisible fragment key and it decides whether the other end ends up
/// holding one session or the whole machine. Both pair screens call this, because two screens
/// saying it separately is the same shape as two builders making the link separately — and that
/// one drifted until the QR was handing out tokens the bridge had never stored.
fn print_scope_line() {
    if std::env::var_os("MARS_PAIR_ALL").is_some() {
        let n = live_session_count().max(1);
        println!();
        println!("  \x1b[38;5;208mThis link shares all {n} sessions on this machine\x1b[0m, not just the one named in it.");
    } else {
        println!("  \x1b[38;5;244m`mars pair --all`   share every session on this machine\x1b[0m");
    }
}

fn live_session_count() -> usize {
    crate::session::socket_dir()
        .ok()
        .and_then(|d| std::fs::read_dir(d).ok())
        .map(|rd| rd.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "sock")).count())
        .unwrap_or(0)
}

/// Can this bridge actually serve the Rover app, or only the socket?
///
/// A LAN link is a page URL: the browser fetches HTML from this bridge and the page then opens the
/// socket. Without a built bundle the bridge answers every path with its own placeholder, so the
/// link resolves, returns 200, and shows a stub. The socket was never the problem; there was no
/// app at that address.
///
/// **This is what makes the LAN route a development path rather than a product one.** The hosted
/// app cannot fill the gap — it is https, and a page served over https may not dial
/// `ws://192.168.x.x`, so the only copy that can talk to this bridge is one this bridge hands out.
/// Shipping that would mean shipping the built client inside the binary. Until it does, the tunnel
/// is the door for everybody, and this predicate gates whether the LAN one is mentioned AT ALL —
/// not whether its absence is explained. A door offered and then withdrawn is worse than one that
/// was never named, and a 200 that is not the app is the most convincing kind of broken.
///
/// `index.html` specifically: this server matches exact files and has no SPA fallback, so a
/// directory without an entry document cannot answer `/rover` whatever else is in it.
fn serves_app() -> bool {
    std::env::var_os("MARS_WEB_DIR")
        .map(std::path::PathBuf::from)
        .is_some_and(|d| d.join("index.html").is_file())
}

fn bind_host() -> &'static str {
    if std::env::var_os("MARS_BRIDGE_LOOPBACK").is_some() { "127.0.0.1" } else { "0.0.0.0" }
}

fn token_file() -> Option<std::path::PathBuf> {
    crate::sys::paths::home_dir().map(|h| h.join(".mars").join("serve.token"))
}
fn read_token() -> Option<String> {
    token_file()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
fn write_token(tok: &str) {
    if let Some(p) = token_file() {
        if let Some(dir) = p.parent() { let _ = std::fs::create_dir_all(dir); }
        let _ = std::fs::write(&p, tok);
        // 0600, and RETROACTIVELY: files written before this line existed inherited the umask
        // (world-readable), and SECURITY.md promises user-only. Applied on every write and on
        // every ensure, so one bridge start heals an old file.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
        }
    }
}
/// Read the persisted token, minting + storing one on first use. Propagates a minting failure
/// rather than serving: a bridge that cannot produce a credential must not accept connections.
fn ensure_token() -> Result<String> {
    if let Some(t) = read_token() {
        // Re-assert 0600 on the existing file — see write_token.
        write_token(&t);
        return Ok(t);
    }
    let t = mint_token()?;
    write_token(&t);
    Ok(t)
}

/// The pairing fingerprint, re-exported from `session` where it now lives.
///
/// It moved because it is not a bridge concept: it identifies THIS MACHINE, and `mars attach` has
/// to answer "is this link about the machine I am sitting at" with no bridge compiled in at all.
/// A `web`-gated identity would have made the local attach shortcut impossible in exactly the
/// build most likely to want it.
fn daemon_fingerprint(session: &str) -> String {
    crate::session::daemon_fingerprint(session)
}

/// `&i=<instance id>` for a link, or nothing when the session cannot be asked.
///
/// A session's name is not stable: Mars names a new one with a number and replaces it with an AI
/// label minutes later. A link that only carries the name stops working at that moment, and the
/// bridge can follow the instance id to the session under whatever name it has now.
fn instance_param(session: &str) -> String {
    crate::session::socket_path(session)
        .ok()
        .and_then(|p| crate::session::identify(&p))
        .map(|(_, id, _)| id)
        .filter(|id| !id.is_empty())
        .map(|id| format!("&i={id}"))
        .unwrap_or_default()
}

// ── mars qr ──────────────────────────────────────────────────────────────────

/// The LAN pairing link: the bundle served by THIS host, with the credentials in the fragment.
///
/// One builder, because it is now printed as a QR, opened in a browser and named in the pair
/// output. Three copies of a URL whose fragment carries a single-use token is three chances for
/// one of them to drift into a link that looks right and pairs nothing.
///
/// The fragment, never a query — it stays out of server logs and out of the Referer header.
/// THE pairing link — the one `mars pair`, `mars pair --link` and `mars pair --open` all hand out.
///
/// Hosted app plus the tunnel over `wss`, which is the only shape that works from everywhere: this
/// machine, a phone on any network, another computer. Pasted into the web view it connects.
///
/// One builder because there were four, and a URL whose fragment carries a single-use token is a
/// bad thing to have four copies of. Two of them had already drifted: `--open` was handing out a
/// loopback address the hosted app cannot dial, and `mars qr` a LAN address the bridge does not
/// even listen on.
/// How a client will reach this bridge. The only thing that differs between pairing links.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reach<'a> {
    /// Through the tunnel, to the hosted app. Works from anywhere the tunnel is not blocked.
    Tunnel { base: &'a str, route: &'a str },
    /// Straight at this machine over the LAN, page and socket both served by the bridge.
    Lan { ip: &'a str },
}

/// THE pairing link. One builder, because there was more than one and they drifted.
///
/// `mars pair` and `mars qr` each grew their own, and the divergence was not cosmetic: the QR's
/// copy called `mint_token` where this one calls `ensure_token`, so it handed out a credential the
/// bridge had never stored and every scan was refused. Two functions that must agree about a token,
/// a fragment format, a route and a protocol version will eventually not, and the one that drifts
/// is the one nobody is looking at.
///
/// The consolidation left a `build_pair_link` wrapper behind that hardcoded `all = false`, and
/// with the last caller gone it was a second builder again — carrying, on its own doc comment, the
/// argument for why a second builder is a bug.
///
/// Optionally offers the WHOLE MACHINE rather than one session.
///
/// A token has always been host-wide — one `~/.mars/serve.token`, one endpoint, and
/// `sessions.list` will name every session to anyone holding it. So `all` grants no access that
/// the link did not already carry; it says the person who ran `mars pair` MEANT to share the
/// machine, and the client adopts every session instead of making somebody discover and tap each
/// one. Being explicit matters because the two readings have different blast radii and the link
/// looked identical either way.
pub fn build_pair_link_all(session: &str, reach: Reach<'_>, all: bool) -> Result<String> {
    // ONE TOKEN, from the file the bridge validates against. Never minted here — a link is a
    // reference to a credential this machine already holds, not an occasion to invent one.
    let token = ensure_token()?;
    let fp = daemon_fingerprint(session);
    let (page, endpoint) = match reach {
        Reach::Tunnel { base, route } => (
            format!("https://mars-terminal.lovable.app/{route}"),
            ws_endpoint(base),
        ),
        Reach::Lan { ip } => {
            let port = default_port();
            (format!("http://{ip}:{port}/rover"), format!("ws://{ip}:{port}/ws"))
        }
    };
    // Appended last and only when set, so a link for one session is byte-identical to what it
    // has always been — an older client parses it exactly as before.
    let all = if all { "&all=1" } else { "" };
    let inst = instance_param(session);
    Ok(format!("{page}#h={endpoint}&id={fp}&t={token}&s={session}&v=rover-1{all}{inst}"))
}

pub fn pair_link(session: &str, tunnel_base: &str, route: &str) -> Result<String> {
    build_pair_link_all(
        session,
        Reach::Tunnel { base: tunnel_base, route },
        std::env::var_os("MARS_PAIR_ALL").is_some(),
    )
}

pub fn lan_pair_url(session: &str) -> Result<String> {
    pair_url_for(session, &lan_ip())
}

/// The same link, aimed at a chosen host.
///
/// **The desktop case must use loopback, and this is not a preference.** The bridge binds
/// `127.0.0.1` only — verified with `lsof`: `TCP 127.0.0.1:8787 (LISTEN)`. The LAN address answers
/// nothing, so `mars pair --open` was opening a browser onto a refused connection while reporting
/// "Paired on open". The QR keeps the LAN address because a phone cannot use loopback; that path
/// needs the bridge bound wider, which is a separate question from this one.
pub fn pair_url_for(session: &str, host: &str) -> Result<String> {
    // READS `--all` LIKE THE TUNNEL LINK DOES. It called `build_pair_link`, which hardcodes
    // `all = false`, so `mars pair --all` printed a tunnel link that shared the machine beside a
    // LAN link that shared one session — two links on one screen disagreeing about what pressing
    // them grants. The flag is a property of the pairing act, not of the transport.
    build_pair_link_all(session, Reach::Lan { ip: host }, std::env::var_os("MARS_PAIR_ALL").is_some())
}


/// `mars pair --desk` — the local link for the full-screen web terminal.
///
/// Aimed at a dev server rather than the hosted app, and at THIS bridge over plain `ws://`. Both
/// are deliberate: `/desk` is not deployed yet, and a page served over http may open a ws socket
/// to the same host, which is the combination that works today without a tunnel.
///
/// It exists because the alternative was telling somebody to write a session into localStorage by
/// hand. A URL is a thing you can paste; a JSON blob typed into a console is not.
pub fn desk_main(session_arg: Option<String>, web: Option<String>) -> Result<()> {
    let session = resolve_session(session_arg)?;
    let web = web.unwrap_or_else(|| "http://localhost:8080".into());
    let port = default_port();
    let token = ensure_token()?;
    let fp = daemon_fingerprint(&session);
    let endpoint = format!("ws://127.0.0.1:{port}/ws");

    if !bridge_listening() {
        println!("  No bridge on :{port}. Start one first:");
        println!("    mars pair --supervise           (or: MARS_BRIDGE_PORT={port} mars pair {session})");
        println!();
    }
    println!("  \x1b[38;5;208mmars\x1b[0m — the web terminal  ·  session \x1b[1m{session}\x1b[0m");
    println!();
    let inst = instance_param(&session);
    println!("  {web}/desk#h={endpoint}&id={fp}&t={token}&s={session}&v=rover-1{inst}");
    println!();
    println!("  Paste that into a browser ON THIS MACHINE. The session must be running on a binary");
    println!("  that knows `Mirror` — if the screen stays black, `mars reboot {session}` is why.");

    // AND THE ONE THAT CAN LEAVE THE MACHINE.
    //
    // The line above is loopback, which is right for the browser on this desk and useless
    // everywhere else — a phone cannot reach `127.0.0.1`, and the hosted app is https and cannot
    // dial `ws://` at all. `--desk` was the fifth builder of this URL and the only one that never
    // learned the tunnel, so "open the web terminal on my phone" had no answer that worked.
    match running_tunnel_url() {
        Some(base) => {
            if let Err(why) = tunnel_answers(&base) {
                eprintln!("{}", tunnel_warning(&why));
            }
            println!();
            println!("  From anywhere else — phone, another laptop — over the tunnel:");
            println!();
            // QUOTED, because the shell eats it otherwise. `&` backgrounds and `#` starts a
            // comment, so an unquoted paste is silently truncated at the first ampersand and the
            // credentials never arrive. Remembering to quote is not the reader's problem to solve
            // at the moment they are copying something they cannot read.
            println!("  mars attach '{}'", pair_link(&session, &base, "desk")?);
        }
        None => {
            println!();
            println!("  No tunnel is running, so there is no link that works off this machine.");
            println!("  `mars pair {session}` brings one up; `mars pair --link` prints the phone's.");
        }
    }
    Ok(())
}

/// `mars pair --open` — the desktop case, with no pairing step at all.
///
/// **The most common way somebody first meets Rover is sitting at the machine running it**, and
/// until now that path went through a phone camera: print a QR, pick up a handset, scan a screen
/// you are already looking at. The link that QR encodes already works in a browser, already serves
/// the bundle from this host, and already carries the credentials in its fragment — so the session
/// is paired before first paint and there is nothing to type, scan or paste.
///
/// LAN only, and that is not a limitation to paper over: the hosted site is `https`, and a page on
/// `https` cannot dial `ws://192.168.x.x`. Serving the bundle from the host is what makes the
/// origin match. `mars pair` (tunnel) is the answer for a phone that is not on this wifi.
pub fn open_main(session_arg: Option<String>) -> Result<()> {
    let session = resolve_session(session_arg)?;
    // THE SAME LINK `mars pair` PRINTS. Not a loopback variant, not a LAN one: one URL that
    // connects wherever it is pasted, which is the whole contract. It needs the tunnel, so the
    // bridge has to be up first.
    if !bridge_listening() {
        println!("  the bridge was not running — starting it");
        supervise_main(Some(session.clone()))?;
        if !wait_for_bridge(std::time::Duration::from_secs(20)) {
            println!();
            println!("  It did not come up within 20s. `mars pair --check` says what is missing.");
            return Ok(());
        }
    }
    let base = match tunnel_state() {
        TunnelState::Ours(b) => b,
        TunnelState::Foreign { api, addrs, port_match } => anyhow::bail!("the bridge is up but has no tunnel of its own — {}", foreign_agent_note(&api, &addrs, port_match.as_deref())),
        TunnelState::None => anyhow::bail!(
            "the bridge is up but its tunnel URL could not be read from ngrok \
             ({}) — see ~/.mars/serve-agent.log",
            ngrok_api_candidates().join(" / ")
        ),
    };
    let url = pair_link(&session, &base, "rover")?;

    // Printed BEFORE the open, and printed whether or not it succeeds. A browser that does not
    // come up must still leave the person holding the link, rather than a command that appeared
    // to do nothing.
    println!("  \x1b[38;5;208mRover\x1b[0m — opening  ·  session \x1b[1m{session}\x1b[0m");
    println!("  {url}");


    match open_in_browser(&url) {
        Ok(()) => {
            println!();
            println!("  Paired on open — no QR, no paste. This link is single-use.");
            println!("  On your phone instead:  mars pair");
        }
        Err(e) => {
            println!();
            println!("  Could not open a browser here ({e}).");
            println!("  Paste the link above into one on this machine — it is already paired.");
        }
    }
    Ok(())
}

/// Is anything answering on the bridge's port?
///
/// A TCP connect, not an HTTP request: the question is whether the port is being served at all,
/// and a bridge that is up but mid-start would answer the socket before it answers a route.
fn bridge_listening() -> bool {
    use std::net::{SocketAddr, TcpStream};
    let addr: SocketAddr = ([127, 0, 0, 1], default_port()).into();
    TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(400)).is_ok()
}

/// Poll until the bridge answers, or give up. Polled rather than slept, so a fast start opens
/// immediately and a slow one is still waited for.
fn wait_for_bridge(limit: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if bridge_listening() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    false
}

/// Hand a URL to the desktop's own browser./// Hand a URL to the desktop's own browser. Not a shell — the URL carries a single-use token, and
/// a token spliced into a shell line is a token in somebody's history.
fn open_in_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    let status = cmd
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("exit {}", status.code().unwrap_or(-1))
    }
}

pub fn qr_main(session_arg: Option<String>) -> Result<()> {
    let session = resolve_session(session_arg)?;
    // A QR NOBODY CAN REACH IS WORSE THAN NO QR. This printed a LAN address while the bridge was
    // bound to loopback, so the code scanned, the phone dialled, and nothing answered — and the
    // failure surfaced as "the host did not answer", which accuses the machine. Say it here, where
    // it is knowable, instead of leaving it to be discovered by a phone.
    if std::env::var_os("MARS_BRIDGE_LOOPBACK").is_some() {
        println!();
        println!("  This bridge is bound to loopback (MARS_BRIDGE_LOOPBACK is set), so a phone");
        println!("  cannot reach it and a QR would point at an address that answers nothing.");
        println!("  Unset it and restart the bridge, or use `mars pair` for the tunnel link.");
        println!();
        return Ok(());
    }
    // Reachable is not the same as useful. Without a bundle every path on this bridge returns its
    // own placeholder, so the code scans, the page loads, returns 200, and is not Rover — which
    // reads as the app being broken rather than as nothing having been built.
    if !serves_app() {
        println!();
        println!("  \x1b[1mmars pair\x1b[0m is the one you want — it prints a link that works from anywhere.");
        println!();
        println!("  \x1b[38;5;244m`mars qr` prints a LAN link, which the bridge can only serve from a locally");
        println!("  built copy of the app (MARS_WEB_DIR). That is a development path; the tunnel");
        println!("  link brings its own app and needs nothing set up.\x1b[0m");
        println!();
        return Ok(());
    }
    // `lan_pair_url`, which now reads `--all` itself — one place decides what a LAN link grants.
    let url = lan_pair_url(&session)?;

    print_wordmark();
    println!();
    // LED BY WHERE YOU ARE, NOT BY THE MECHANISM.
    //
    // This screen used to open with a QR, which answers "how" before anyone has decided "which".
    // The QR only serves one of the three cases — a phone on this wifi — and it is the case a
    // person sitting at this machine is least likely to be in. Three routes, each named by the
    // situation it belongs to, and the mechanism second.
    println!("  \x1b[38;5;208mRover\x1b[0m — your sessions, on a screen  ·  session \x1b[1m{session}\x1b[0m");
    println!();
    println!("  \x1b[1mOn this machine\x1b[0m      mars pair --open        opens a browser, already paired");
    println!("  \x1b[1mOn your phone\x1b[0m        scan the code below     same wifi as this machine");
    println!("  \x1b[1mAnother computer\x1b[0m     paste the link below    any network, via the tunnel");
    print_scope_line();
    println!();
    print_qr(&url);
    println!();
    println!("  {url}");
    println!("  single-use  ·  `mars serve` accepts the connection");
    // THE FOURTH DOOR, named on the screen that hands out the link. `mars attach` reads the same
    // fragment a browser does, so somebody who already has this URL in their scrollback has no
    // reason to reach for a browser. The quoting warning rides along because an unquoted paste
    // fails silently — the shell truncates at the first `&` and the link arrives credential-less.
    println!("  in a terminal, the same link attaches:  \x1b[1mmars attach '<link>'\x1b[0m  (quoted — the shell eats `#` and `&`)");
    Ok(())
}

/// Render a compact QR with half-block characters — one glyph encodes TWO vertical
/// modules (▀ ▄ █ space), so it's ~half the height of a full-cell QR while still
/// scanning on any terminal theme (black ink on a white quiet zone).
fn print_qr(text: &str) {
    let qr = match qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium) {
        Ok(q) => q,
        Err(_) => {
            println!("  (url too long to QR — open the link below)");
            return;
        }
    };
    let n = qr.size();
    let q = 2i32; // quiet zone; get_module() returns false (white) out of bounds
    let dark = |x: i32, y: i32| qr.get_module(x, y);
    let mut s = String::new();
    let mut y = -q;
    while y < n + q {
        s.push_str("  \x1b[30;47m"); // indent + black-on-white
        for x in -q..n + q {
            let top = dark(x, y);
            let bot = dark(x, y + 1);
            s.push(match (top, bot) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        s.push_str("\x1b[0m\n");
        y += 2;
    }
    print!("{s}");
}

/// The ROVER wordmark with a small left-justified `mars` above it.
fn print_wordmark() {
    println!("  \x1b[38;5;244mmars\x1b[0m");
    for line in [
        "██████╗  ██████╗ ██╗   ██╗███████╗██████╗",
        "██╔══██╗██╔═══██╗██║   ██║██╔════╝██╔══██╗",
        "██████╔╝██║   ██║██║   ██║█████╗  ██████╔╝",
        "██╔══██╗██║   ██║╚██╗ ██╔╝██╔══╝  ██╔══██╗",
        "██║  ██║╚██████╔╝ ╚████╔╝ ███████╗██║  ██║",
        "╚═╝  ╚═╝ ╚═════╝   ╚═══╝  ╚══════╝╚═╝  ╚═╝",
    ] {
        println!("  \x1b[38;5;208m{line}\x1b[0m");
    }
}

// ── mars serve ───────────────────────────────────────────────────────────────

/// Where the bridge records which daemon instance it is serving.
///
/// A session name is a label the engineer changes; an instance id is not. Persisting it is what
/// lets a bridge started as `mars serve <name>` come back up after that name has moved — the case
/// a launchd-supervised bridge hits on its very next restart.
fn instance_note() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".mars/serve.instance"))
}

fn remember_instance(id: &str) {
    if let Some(p) = instance_note() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(p, id);
    }
}

fn remembered_instance() -> Option<String> {
    let s = std::fs::read_to_string(instance_note()?).ok()?;
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// `mars pair --supervise` — hand the bridge to launchd so it stops being a child of the session
/// it serves.
///
/// This is not merely crash recovery, which is how it was first scoped. A bridge started by hand
/// from a terminal is a child of THAT terminal — and if that terminal is a pane in the session
/// being bridged, rebooting the session kills its own bridge and the tunnel with it. Observed
/// exactly once and immediately: the phone lost the machine at the moment the reboot succeeded.
///
/// Under launchd the bridge's parent is launchd, so it is genuinely outside the blast radius
/// rather than merely believed to be.
pub fn supervise_main(session_arg: Option<String>) -> Result<()> {
    let session = resolve_session(session_arg)?;
    let home = crate::sys::paths::home_dir().ok_or_else(|| anyhow!("no home directory"))?;
    let exe = std::env::current_exe()?;
    let label = "com.mars.rover-bridge";
    let plist = home.join("Library/LaunchAgents").join(format!("{label}.plist"));
    // The flag KeepAlive watches. Absent, launchd never starts the job at all — which is why
    // supervision has been silently off on this machine for as long as the plist has existed.
    let flag = home.join(".mars/serve.enabled");
    let log = home.join(".mars/serve-agent.log");

    if let Some(d) = plist.parent() {
        std::fs::create_dir_all(d)?;
    }
    if let Some(d) = flag.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&flag, "1\n")?;

    // PATH is CAPTURED, not guessed.
    //
    // launchd hands its jobs a bare PATH, and everything downstream inherits it: the bridge, the
    // `mars reboot` it spawns, the daemon that spawns, and every shell in every pane. A hardcoded
    // list is a guess about where the engineer's tools live, and it was wrong immediately — the
    // first supervised reboot produced a session where `claude` could not be run at all, because
    // it lives in ~/.local/bin and the list did not say so.
    //
    // This command is being run from the engineer's own shell, so the correct PATH is right here
    // in the environment. Take it, and union the essentials in case it is unusually bare — a
    // supervised job that cannot find `ngrok` fails in a way nobody would connect to this.
    let mut dirs: Vec<String> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    for must in [
        "/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin",
        &home.join(".cargo/bin").display().to_string(),
        &home.join(".local/bin").display().to_string(),
    ] {
        if !dirs.iter().any(|d| d == must) {
            dirs.push(must.to_string());
        }
    }
    let path = dirs.join(":");

    // `pair`, and the CURRENT session name. The plist shipped before this hardcoded `serve 0`,
    // and session 0 had been renamed days earlier — so the one time launchd did start the bridge
    // it bound to a name that no longer existed.
    std::fs::write(&plist, format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>pair</string>
        <string>{session}</string>
    </array>
    <!-- launchd agents get a bare PATH; ngrok is in Homebrew and mars in cargo's bin. -->
    <key>EnvironmentVariables</key>
    <dict><key>PATH</key><string>{path}</string></dict>
    <!-- Alive only while the flag exists, so `mars killall` deleting it is a real off switch. -->
    <key>KeepAlive</key><dict><key>PathState</key><dict><key>{flag}</key><true/></dict></dict>
    <key>RunAtLoad</key><true/>
    <key>ThrottleInterval</key><integer>5</integer>
    <key>ProcessType</key><string>Background</string>
    <key>StandardOutPath</key><string>{log}</string>
    <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        exe = exe.display(),
        path = path,
        flag = flag.display(),
        log = log.display(),
    ))?;

    let domain = format!("gui/{}", unsafe { libc::getuid() });
    // Boot it out first so a changed plist is actually re-read; failure here is normal when it
    // was not loaded, so it is ignored rather than reported as a problem.
    let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{label}")]).output();
    let out = Command::new("launchctl")
        .args(["bootstrap", &domain, &plist.display().to_string()])
        .output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "launchctl bootstrap failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // Report what launchd actually did rather than assuming the bootstrap took — the previous
    // plist was "installed" and not running for days without anything saying so.
    let state = Command::new("launchctl")
        .args(["print", &format!("{domain}/{label}")])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let running = state.lines().any(|l| l.trim().starts_with("state = running"));
    println!("  supervised   {}", plist.display());
    println!("  session      {session}");
    println!("  state        {}", if running { "running" } else { "loaded (starting)" });
    println!("  logs         {}", log.display());
    println!("\nthe bridge is launchd's child now, so a session reboot cannot take it down.");
    Ok(())
}

/// Is Rover's agent up, and what did it cost to get there?
///
/// A cold turn is ~4.3s of process start, auth and first token before a word can be said. Paying
/// that AFTER somebody has asked is the whole of "why is this thing slow"; paying it when the
/// phone connects spends it while they are still reading the briefing.
///
/// The mark is gated on this, so the control appears when it can actually be used rather than
/// sitting there looking broken for the first four seconds.
/// 0 warming · 1 ready · 2 unavailable.
///
/// Three states rather than a boolean, because "not ready yet" and "this will never work" are
/// opposite facts that a boolean renders identically — and the phone has to draw them differently:
/// one is worth waiting through, the other is worth explaining.
/// When each pane last interrupted somebody, for the whole bridge process.
///
/// **Was one map per connection**, on the argument that "a reconnect is a new session and the
/// phone's own 60s dedup covers the replay". The second half of that is the load-bearing part
/// and still holds — a map that outlived the process would mean a notification nobody received
/// still burning its hour, so this stays in memory and is deliberately NOT written to disk.
///
/// The first half does not hold. The phone's dedup window is 60 seconds; `push_cooldown_secs`
/// is an hour. Any reconnect more than a minute apart therefore re-notified the same stalled
/// pane, and reconnects are routine — a network change, a backgrounded tab, a tunnel blip. The
/// promise of one interrupt per pane per hour quietly became one per minute under a flapping
/// link, which is the regression the flap selfcheck exists to catch.
///
/// Process-wide is also what makes the machine-wide ceiling meaningful: two phones attached to
/// one host are two connections, and a ceiling counted per connection would not be one.
static NOTIFY_SENT: std::sync::Mutex<Option<std::collections::HashMap<String, u64>>> =
    std::sync::Mutex::new(None);

/// Run `f` against the shared cooldown map.
fn with_notify_sent<T>(f: impl FnOnce(&mut std::collections::HashMap<String, u64>) -> T) -> T {
    let mut g = NOTIFY_SENT.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(std::collections::HashMap::new))
}

/// The tag on a binary frame.
///
/// Mirror bytes travel as a BINARY WebSocket frame; everything else on this socket stays JSON
/// text. A repaint of a 200×50 grid is ~45 KB of ANSI, which base64 inflates by a third and the
/// client then walks character by character to undo — about 250 KB of garbage per frame, and at
/// ten frames a second of heavy output that is the GC pause people read as a terminal being
/// unreliable rather than merely slow. There is no cheap partial win: `atob` and the character
/// loop are small next to `JSON.parse` of a multi-kilobyte string, so it is binary or nothing.
///
/// One byte, because there is exactly one kind of binary frame — and a tag with room to grow is a
/// tag somebody will grow into a second protocol.
const BIN_MIRROR: u8 = 1;

static ROVER_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static ROVER_RAMP_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ROVER_DETAIL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub fn rover_status() -> (&'static str, u64, String) {
    let st = match ROVER_STATE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => "ready",
        2 => "unavailable",
        _ => "warming",
    };
    (
        st,
        ROVER_RAMP_MS.load(std::sync::atomic::Ordering::Relaxed),
        ROVER_DETAIL.lock().map(|d| d.clone()).unwrap_or_default(),
    )
}

/// Warm the agent in the background. Idempotent: a second phone connecting must not start a
/// second warm-up, which would spend a whole turn to learn something already known.
fn warm_rover(session: String) {
    // PER SESSION, not per process.
    //
    // This was one machine-wide flag, and its comment justified it correctly for the case it was
    // written for: a second PHONE joining the same session must not warm twice. But the thing
    // being warmed is per session — `chat.json` lives in the session's own directory — so on a
    // host running several sessions the first one to connect warmed and created its thread, and
    // every session after it hit the flag, never warmed, and had no thread at all.
    //
    // The user-visible shape of that: the second session shows "Rover ready" (the state is
    // process-global too), and then pays the entire cold cost inline on the first question, with
    // nothing covering it. Which is the "it needs a few seconds at the start" complaint — not once
    // per app launch, but once per session, unhidden, after the UI has claimed to be ready.
    static WARMING: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
        std::sync::Mutex::new(None);
    {
        let Ok(mut set) = WARMING.lock() else { return };
        let set = set.get_or_insert_with(std::collections::HashSet::new);
        if !set.insert(session.clone()) {
            return; // this session is already warming or warm
        }
    }
    let warming_key = session.clone();
    thread::spawn(move || {
        let (ms, err) = crate::manager::rover_warm(&session, crate::worklog::now_secs());
        ROVER_RAMP_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
        match err {
            None => {
                ROVER_STATE.store(1, std::sync::atomic::Ordering::Relaxed);
                crate::session::debug_log(&format!("[rover] agent warm in {ms}ms"));
            }
            Some(why) => {
                // Keep it short — this is drawn on a phone, under a heading that already says
                // which subsystem it is about.
                let why = why.lines().next().unwrap_or("agent did not start").chars().take(120).collect::<String>();
                if let Ok(mut d) = ROVER_DETAIL.lock() {
                    *d = why.clone();
                }
                ROVER_STATE.store(2, std::sync::atomic::Ordering::Relaxed);
                crate::session::debug_log(&format!("[rover] warm-up failed after {ms}ms: {why}"));
                // Let the next connection try again. A failure here is often transient — a laptop
                // that woke with no network yet — and latching it until the bridge restarts turns
                // a bad minute into a dead feature for the rest of the session.
                if let Ok(mut set) = WARMING.lock() {
                    if let Some(set) = set.as_mut() {
                        set.remove(&warming_key);
                    }
                }
            }
        }
    });
}

pub fn serve_main(session_arg: Option<String>) -> Result<()> {
    let session = resolve_session(session_arg)?;
    let mut socket = session::socket_path(&session)?;
    let mut session = session;
    if !socket.exists() {
        // The name we were given no longer resolves — almost always because the session was
        // renamed. An instance id is minted once per daemon and survives renames, so follow the
        // one this bridge served last. Without this, a supervised `mars serve <name>` dies on
        // every restart after a rename and the phone is simply cut off — exactly what the
        // per-connection re-resolve below already exists to prevent, missing at startup.
        match remembered_instance().and_then(|id| session::socket_for_instance(&id)) {
            Some((name, p)) => {
                eprintln!("session '{session}' is gone — following the rename to '{name}'");
                session = name;
                socket = p;
            }
            None => {
                return Err(anyhow!("session '{session}' has no socket — is it running? (`mars ls`)"));
            }
        }
    }
    // Bind to the session's DIRECTORY, not its name and not the daemon's instance id.
    //
    // Not the name: `mars rename` moves the socket, so a path captured here goes stale and the
    // bridge keeps accepting phones while forwarding nothing.
    //
    // Not the instance id either, which is what this used to do. An instance id is `pid-nanos`,
    // minted afresh on every daemon start — immutable, but not DURABLE. It names a process, and
    // the process is exactly what `mars reboot` replaces. A bridge holding one across a restart
    // found nothing and refused every connection from then on: a locked-out phone, delivered by
    // the feature meant to save a trip to the keyboard.
    //
    // A session outlives its daemons and its own name; the directory under ~/.mars/sessions is
    // what carries that. Resolve through it per connection and both a rename and a reboot are
    // followed with no restart here at all.
    let instance_id = session::identify(&socket).map(|(_, id, _)| id).unwrap_or_default();
    let session_dir = crate::manager::existing_session_dir_pub(&session)
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_default();
    if session_dir.is_empty() && instance_id.is_empty() {
        return Err(anyhow!(
            "session '{session}' has neither a manager directory nor an instance id — is it an \
             older `mars`? Restart the session so the bridge can follow it."
        ));
    }
    // Record who this bridge serves and where to find it. The session directory is what a daemon
    // checks on boot to decide whether it should be starting one; the pid is what `mars reboot`
    // signals so the replacement runs the binary on disk rather than this one.
    if !session_dir.is_empty() {
        crate::session::remember_paired_session(&session_dir);
    }
    if let Some(h) = crate::sys::paths::home_dir() {
        let _ = std::fs::create_dir_all(h.join(".mars"));
        let _ = std::fs::write(h.join(".mars/serve.pid"), std::process::id().to_string());
    }
    // Remember it: this is what a later start reads when the name it was given has moved.
    remember_instance(&instance_id);
    let port = default_port();
    // Bind localhost; cloudflared fronts it with a public https/wss URL, so the phone
    // (loading the app from Lovable over https) can reach this bridge over wss without a
    // LAN/cert dance.
    let listener = match TcpListener::bind((bind_host(), port)) {
        Ok(l) => l,
        // A bridge is already running (commonly the launchd agent owns :8787). Don't stand up a
        // second one — just reprint the pairing QR for the live tunnel, so `mars serve` doubles
        // as "show me the QR" (to add another phone).
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return reprint_running(&session, false),
        Err(e) => return Err(e.into()),
    };

    // ACCEPT FIRST, THEN PROVE THE PATH. The check below fetches this bridge's own public URL and
    // waits for an answer; when connections were only accepted after it, nothing could answer, so
    // every probe ran out its 12 s and every start was unreachable for about two minutes — phones
    // and desk tabs queued in the backlog while the bridge tested whether they could connect.
    let accepting = {
        let (socket, instance_id, session_dir) = (socket.clone(), instance_id.clone(), session_dir.clone());
        thread::spawn(move || accept_loop(listener, socket, instance_id, session_dir))
    };
    // Alerts leave by this machine's own connection, so they do not wait for the tunnel.
    thread::spawn(crate::push::watch);
    let (_tunnel, base, attached) = start_tunnel(port)?;
    if let Some(api) = attached {
        println!("  riding the ngrok agent at {api} — endpoint {} added, removed when this bridge stops", attach_name(port));
        keep_attached(api, port, session.clone(), base.clone());
    }
    let app_url = pair_link(&session, &base, "rover")?;
    let endpoint = ws_endpoint(&base);
    let holds = holds_address(port, &base);
    if holds.is_some() {
        keep_shared(port, base.clone());
    }

    // Prove the path before showing a QR. A QR that cannot work is worse than an error: it moves
    // the failure onto a device with no diagnostics.
    //
    // Retried, because ngrok reports its URL before the edge is routing to it — checking once, at
    // the earliest possible moment, tests the tunnel at exactly the instant it is least likely to
    // answer.
    let https = endpoint.replacen("wss://", "https://", 1);
    // A direct bridge has no tunnel to probe: its address was handed to it by whoever runs the
    // machine, and from inside the machine that address is often not reachable at all.
    let mut checked = if direct_base().is_some() { Vec::new() } else { verify_public(&https) };
    for attempt in 1..=4 {
        if !checked.iter().any(|c| c.failed()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(750 * attempt));
        checked = verify_public(&https);
    }
    // A NOTE, never a gate.
    //
    // This probe leaves the host, crosses the internet and comes back to the same host. That is a
    // hairpin, and it fails for reasons that have nothing to do with whether a phone can connect:
    // a VPN, split-horizon DNS, a captive network. On the machine this was written on it fails
    // every single time — four `utun` interfaces — while phones connect immediately.
    //
    // So it cannot tell "the tunnel is broken" from "the tunnel is not visible from here", and
    // something that cannot tell those apart has no business refusing to print a QR. It once did
    // exactly that, and under a supervisor it exited rather than serve: a working tunnel produced
    // a bridge restarting every five seconds, each restart killing the ngrok it had just started.
    //
    // The phone is the only instrument that can actually answer this. Show it the QR and let it.
    if checked.iter().any(|c| c.failed()) {
        print_checks("bridge", &checked);
        println!(
            "  \x1b[38;5;244mcould not reach the tunnel FROM THIS MACHINE — normal behind a VPN or \n\
             \x20 split-horizon DNS, and not evidence that your phone cannot. Scan and see.\x1b[0m"
        );
    } else {
        print_checks("bridge", &checked);
    }
    // "Reachable" above means something answered. On an address machines share, say who.
    if let Some(why) = direct_base().is_none().then(|| answered_elsewhere(&base)).flatten() {
        println!("{}", tunnel_warning(&why));
    }
    println!();

    print_wordmark();
    println!();
    print_qr(&app_url);
    println!();
    println!("  \x1b[38;5;208mRover\x1b[0m — scan to pair · session \x1b[1m{session}\x1b[0m");
    // Report what was OBSERVED, not what was configured.
    //
    // This used to read the raw MARS_NGROK_DOMAIN env var and call anything else "ephemeral". Two
    // ways to be wrong, and it managed both: it ignored `ngrok_domain()`, which also reads config,
    // and — the real error — it inferred stability from whether Mars had been TOLD a domain. ngrok
    // now gives free accounts a permanent one automatically, so a URL can be perfectly stable
    // while Mars knows nothing about it, and the engineer is told to fix something that is not
    // broken.
    //
    // Mars cannot know another product's account policy. It can know whether this is the same URL
    // it saw last time, which is the thing the reader actually cares about.
    let url_note = crate::sys::paths::home_dir().map(|h| h.join(".mars/serve.url"));
    let previous = url_note.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
    // A link that now names its machine is the same address as the one that did not.
    let plain = |e: &str| e.replace(&machine_route(&crate::session::machine_id()), "");
    let same_as_before = previous.as_deref().map(|p| plain(p.trim())) == Some(plain(&endpoint));
    if let Some(p) = &url_note {
        let _ = std::fs::write(p, &endpoint);
    }
    if same_as_before {
        println!("  \x1b[38;5;35mstable endpoint\x1b[0m — same URL as last start; paired phones reconnect with no re-scan");
    } else if ngrok_domain().is_some() {
        println!("  \x1b[38;5;35mpinned domain\x1b[0m — this URL is reserved and survives restarts");
    } else if previous.is_some() {
        println!("  \x1b[38;5;208mthe URL changed since last start\x1b[0m — paired phones need to re-scan");
    } else {
        println!("  \x1b[38;5;244mfirst pairing\x1b[0m — the next start will report whether this URL held");
    }
    match holds {
        Some(true) => println!("  \x1b[38;5;244mshared ngrok address\x1b[0m — this machine holds it; up to three machines on this account can be paired at once"),
        Some(false) => println!("  \x1b[38;5;244mshared ngrok address\x1b[0m — another machine on this ngrok account holds it, and this one is reached through it (three machines at most)"),
        None => {}
    }
    println!("  bridge live · Ctrl-C to stop");
    println!("  {app_url}");

    // The tunnel lives as long as `_tunnel` does, so wait here for the accept loop.
    let _ = accepting.join();
    Ok(())
}

/// Serve every connection to the bridge port, each on its own thread.
fn accept_loop(listener: TcpListener, socket: std::path::PathBuf, instance_id: String, session_dir: String) {
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        // Re-resolve per connection: follow a rename, and REFUSE loudly when the instance is
        // gone rather than serving an empty board. Silent success is the failure mode that makes
        // a misdirected bridge indistinguishable from a broken client.
        let fallback = socket.clone();
        let id = instance_id.clone();
        let dir_id = session_dir.clone();
        thread::spawn(move || {
            // Directory first — it survives both a rename and a reboot. The instance id is kept
            // only as a fallback for a session with no manager directory yet.
            let found = crate::session::socket_for_session_dir(&dir_id)
                .or_else(|| crate::session::socket_for_instance(&id));
            let sock = match found {
                Some((name, p)) => {
                    if p != fallback {
                        crate::session::debug_log(&format!(
                            "[rover] session followed a rename → '{name}' ({})",
                            p.display()
                        ));
                    }
                    p
                }
                None => {
                    crate::session::debug_log(
                        "[rover] session instance is gone — refusing the connection",
                    );
                    return;
                }
            };
            if let Err(e) = handle_conn(stream, &sock) {
                crate::session::debug_log(&format!("[rover] conn ended: {e}"));
            }
        });
    }
}

/// Read the live public tunnel URL from ngrok's local inspection API (`MARS_NGROK_API`, default
/// 127.0.0.1:4040 and the next few ports), so we can reprint the pairing QR for an already-running
/// bridge without standing up a second server.
/// The header `serve_static` stamps on its reply, and the only proof a tunnel reaches THIS bridge.
const BRIDGE_HEADER: &str = "X-Mars-Bridge";

/// Does the public URL actually reach this bridge?
///
/// ngrok's local API is not evidence. It reports the agent's own belief, and the failure that cost
/// an evening was an agent that believed it had a tunnel while the edge session was gone: the phone
/// got `ERR_SSL_PROTOCOL_ERROR` while `/api/tunnels` went on listing a healthy https URL, so every
/// local check said "fine" and the one thing that mattered was broken. This asks from OUTSIDE, over
/// the public name, and requires our own header in the answer.
///
/// A failure here is weaker evidence than a success. A reply has been to ngrok's edge and back, so
/// it proves the path; a silence could equally be this laptop's own network. So every caller REPORTS
/// this and none of them refuse to work because of it.
///
/// Never call it from the serving thread: the request comes back to this process, and a bridge
/// waiting on its own answer cannot give one.

/// Run the notification gates over one board and, if something has earned an interrupt, render the
/// frame for it.
///
/// `sent` is this connection's cooldown memory — keyed on `<session>:<pane>` rather than on
/// content, because the failure it exists to prevent wrote different words every single time.
/// THE READER'S OWN SETTINGS, not the compiled ones.
///
/// This passed `Tuning::default()`, so `push_min_stall_secs`, `push_stale_secs` and
/// `push_cooldown_secs` did nothing on the one path that reads them — they are documented as
/// editable, `tuning.rs` writes them into `~/.config/mars/tuning.json` on first run, and every
/// install ran the built-in numbers regardless. It also made the feature untestable: the stall
/// floor is ten minutes and there was no way to lower it.
///
/// `t` is threaded in rather than loaded here: boards arrive about once a second, and re-reading
/// a config file at that rate to answer a question that changes when a person edits it would be
/// a file read per second forever.
fn notify_for_board(
    board_json: &str,
    t: &crate::tuning::Tuning,
) -> Option<String> {
    let session = serde_json::from_str::<serde_json::Value>(board_json)
        .ok()?["session"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let watched = crate::manager::presence_watched(&session);
    let ts = crate::worklog::now_secs();
    with_notify_sent(|sent| {
        let frame = notify_frame_from_board(board_json, watched, sent, ts, t);
        // A CEILING THAT DROPS SOMETHING SHOULD SAY SO. Reaching it means the gates upstream
        // found four things worth a person in a day, which is a claim about the classifier
        // rather than about the day — and silent suppression hides the one piece of evidence
        // that would correct it.
        //
        // Asked precisely: "would this have fired but for the ceiling?" A ceiling merely in
        // force while nothing was eligible has suppressed nothing and is not worth reporting.
        // The probe runs against a COPY of the cooldown map, so asking cannot itself record a
        // send and burn the pane's hour.
        if frame.is_none() && crate::manager::over_ceiling(sent, ts, t) {
            let mut relaxed = t.clone();
            relaxed.push_max_per_hour = u64::MAX;
            relaxed.push_max_per_day = u64::MAX;
            let mut probe = sent.clone();
            if notify_frame_from_board(board_json, watched, &mut probe, ts, &relaxed).is_some() {
                note_ceiling_hit(&session, ts);
            }
        }
        // N2, only when N1 had nothing. A person blocking a machine outranks work that is merely
        // waiting to be landed, and this call is allowed one interrupt.
        frame.or_else(|| notify_frame_for_reports(watched, sent, ts, t))
    })
}

/// The disk half of N2, kept out of `brief_push_candidate` so the rules stay drivable by a
/// selfcheck — the same split that exists for the board, and for the same reason.
///
/// **Rationed, because boards arrive about once a second.** An unrationed directory read here
/// would be a `readdir` per second forever: the identical objection that keeps `Tuning` from
/// being re-read on this path, and the write-amplification shape `mars manager health` exists to
/// catch. A report is written once and then does not change, so noticing it a minute late costs
/// nothing — it has already been waiting for the length of a worker run.
fn notify_frame_for_reports(
    watched: bool,
    sent: &mut std::collections::HashMap<String, u64>,
    ts: u64,
    t: &crate::tuning::Tuning,
) -> Option<String> {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !t.push_enabled || watched {
        return None;
    }
    let prev = LAST.load(std::sync::atomic::Ordering::Relaxed);
    if ts.saturating_sub(prev) < 60 {
        return None;
    }
    LAST.store(ts, std::sync::atomic::Ordering::Relaxed);

    let reports: Vec<crate::manager::ReportFacts> = crate::briefs::list()
        .into_iter()
        .filter(|b| b.state == crate::briefs::State::Reported)
        .filter_map(|b| {
            let r = b.report?;
            Some(crate::manager::ReportFacts {
                id: b.id,
                title: b.title,
                outcome: r.outcome,
                met: r.met,
                total: r.total,
            })
        })
        .collect();
    let n = crate::manager::brief_push_candidate(&reports, watched, sent, ts, t)?;
    sent.insert(n.key.clone(), ts);
    let mut out = serde_json::json!({
        "t": "notify", "key": n.key, "title": n.title, "body": n.body,
    });
    if let Some(s) = n.stakes {
        out["stakes"] = serde_json::json!(s);
    }
    Some(out.to_string())
}

/// Record a suppressed interrupt, at most once an hour.
///
/// Boards arrive about once a second, so an unrationed note here would write the same fact
/// thousands of times — the exact write-amplification shape `mars manager health` exists to
/// catch. One an hour is enough to see it in the report and cheap enough to leave on.
fn note_ceiling_hit(session: &str, ts: u64) {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let prev = LAST.load(std::sync::atomic::Ordering::Relaxed);
    if ts.saturating_sub(prev) < 3600 {
        return;
    }
    LAST.store(ts, std::sync::atomic::Ordering::Relaxed);
    crate::manager::record_event(
        "push_ceiling",
        ts,
        serde_json::json!({ "session": session, "target": "push" }),
    );
}

/// The reader, separated from the I/O so a selfcheck can drive it.
///
/// **This split is the point.** The six gates were written, tested, and passed for weeks while
/// nothing called them — and a reader that misspells one field name reproduces exactly that: every
/// gate green, every board silently ineligible. The test that matters is not "do the rules work",
/// it is "does a real board reach the rules".
pub fn notify_frame_from_board(
    board_json: &str,
    watched: bool,
    sent: &mut std::collections::HashMap<String, u64>,
    ts: u64,
    t: &crate::tuning::Tuning,
) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(board_json).ok()?;
    let session = v["session"].as_str().unwrap_or("").to_string();
    let facts: Vec<crate::manager::PaneFacts> = v["rows"]
        .as_array()?
        .iter()
        .map(|r| crate::manager::PaneFacts {
            session: session.clone(),
            pane: r["name"].as_str().unwrap_or("a workspace").to_string(),
            verdict: r["verdict"].as_str().unwrap_or("").to_string(),
            cmd: r["cmd"].as_str().map(str::to_string),
            // Silence, not run time — see `quietSecs` in `mobile_board_json`. Falls back to
            // `ageSecs` only for a board old enough not to carry it, where the two agree for the
            // short-lived commands that case covers.
            stall_secs: r["quietSecs"].as_u64().or_else(|| r["ageSecs"].as_u64()).unwrap_or(0),
            prompt: r["blocked"]["prompt"]
                .as_str()
                .or_else(|| r["facts"]["now"].as_str().filter(|_| r["facts"]["state"] == "waiting"))
                .map(str::to_string),
            asks: r["blocked"]["options"].as_array().is_some_and(|o| !o.is_empty())
                || r["facts"]["state"] == "waiting",
            finished: r["facts"]["now"]
                .as_str()
                .filter(|now| r["facts"]["state"] == "finished" && !now.is_empty())
                .map(str::to_string),
        })
        .collect();
    let n = crate::manager::push_candidate(&facts, watched, sent, ts, t)?;
    sent.insert(n.key.clone(), ts);
    let mut out = serde_json::json!({
        "t": "notify", "key": n.key, "title": n.title, "body": n.body,
    });
    if let Some(s) = n.stakes {
        out["stakes"] = serde_json::json!(s);
    }
    // The pane the tap should land on. Without it the notification opens the app and leaves you to
    // find the thing yourself, which is most of the way back to not having been told.
    if let Some(p) = v["rows"].as_array().and_then(|rows| {
        rows.iter().find(|r| r["name"].as_str() == Some(n.pane.as_str()))
            .and_then(|r| r["paneId"].as_str())
    }) {
        out["paneId"] = serde_json::json!(p);
    }
    Some(out.to_string())
}

/// A failed tunnel probe, and what to actually do about it.
///
/// The remedy used to be one fixed paragraph, on the reasoning that it is the same problem
/// wherever it is noticed. It is not. "Restart the tunnel" is right for a dead agent and actively
/// wrong for a filtered one — restarting mints a fresh random `.ngrok-free.dev` name that gets
/// blocked exactly like the last one, so the advice produces a loop that reads as ngrok "going
/// stale" when nothing has gone stale at all. Cost us an evening. The fault carries its own
/// remedy now, because a diagnosis whose fix does not follow from it is not a diagnosis.
struct TunnelFault {
    why: String,
    remedy: Vec<String>,
}

fn restart_remedy() -> Vec<String> {
    vec![
        "   A phone will not reach this machine until the tunnel is replaced:".into(),
        "   stop the bridge, then run `mars pair` again. If Mars started the ngrok agent, stop".into(),
        "   that too; if the tunnel is an endpoint of an agent you run yourself, check that".into(),
        "   agent instead — Mars does not touch it.".into(),
        "   (Away from the machine, this is what the phone reports as \"the host did not answer\".)".into(),
    ]
}

/// The tunnel's hostname, for probes that need to address it directly.
fn host_of(base: &str) -> Option<String> {
    let rest = base.split("://").nth(1).unwrap_or(base);
    let host = rest.split('/').next()?.split('@').next_back()?;
    (!host.is_empty()).then(|| host.to_string())
}

/// Is something between here and ngrok's edge answering FOR this host?
///
/// The signature is a middlebox doing SNI inspection: it lets the TCP connection through, reads
/// the hostname out of the TLS ClientHello, and replies in plaintext instead of completing the
/// handshake — which surfaces as a corrupt-record error rather than anything that says "blocked".
/// Tunnel domains are a standard category for these filters, so the case is common and looks
/// nothing like its cause.
///
/// Proof rather than inference: ask the same host over plain HTTP and read where it sends us. The
/// edge's own http→https redirect points back at itself; a filter points at its warning page, and
/// that hostname is the name of the thing blocking you. Redirects are NOT followed — the redirect
/// is the evidence, and following it throws the evidence away and reports on the warning page.
fn intercepted_by(host: &str) -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(5))
        .build();
    let resp = match agent.get(&format!("http://{host}/")).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(_) => return None,
    };
    let loc = resp.header("location")?;
    let target = loc.split("://").nth(1)?.split('/').next()?;
    let target = target.split(':').next()?.trim_end_matches('.');
    if target.is_empty() || target.eq_ignore_ascii_case(host) {
        return None; // plain http→https on the same host is the edge behaving correctly
    }
    // Anything still inside ngrok is ngrok's business — an interstitial, a moved edge — not a
    // third party standing in front of it.
    const NGROK: [&str; 5] = ["ngrok.com", "ngrok.io", "ngrok.app", "ngrok-free.dev", "ngrok-free.app"];
    if NGROK.iter().any(|d| target.ends_with(d)) {
        return None;
    }
    Some(target.to_string())
}

/// One JSON row per brief — the single definition of what the board sends.
///
/// It was written out twice, once for `brief.list` and once to re-send the board after an
/// override. Two copies of a wire shape is two places a field gets added to and one place it gets
/// forgotten, and the field most likely to be forgotten is the newest — which here is the whole
/// decision set.
fn brief_rows() -> Vec<serde_json::Value> {
    crate::briefs::list()
        .into_iter()
        .map(|b| {
            let decisions = crate::briefs::dir()
                .map(|d| crate::briefs::decisions_of(&d.join(&b.id)))
                .unwrap_or_default();
            serde_json::json!({
                "id": b.id, "title": b.title, "state": b.state.label(),
                "priority": b.priority, "branch": b.branch,
                "addresses": b.addresses, "createdTs": b.created_ts,
                // The forks are what approval reads, and the verify list is what pressing assign
                // authorises to run. Both belong on the card rather than one tap in: a command
                // nobody saw is a command nobody approved.
                //
                // `decisions` carries the same design with its ALTERNATIVES intact — you cannot
                // override an option you cannot see. `forks` stays alongside so a client older
                // than this field degrades to the line it already rendered rather than to nothing.
                // THE IDEA LEADS. The card shows this and a count of the decisions; the rulings
                // themselves belong on the surface where they are argued with, not on one that is
                // scanned.
                "idea": b.idea,
                "forks": b.forks, "verify": b.verify,
                "decisions": decisions.iter().map(|d| serde_json::json!({
                    "id": d.id, "layer": d.layer, "question": d.question,
                    "dependsOn": d.depends_on, "stale": d.stale, "overridden": d.overridden,
                    "options": d.options.iter().map(|o| serde_json::json!({
                        "key": o.key, "text": o.text, "chosen": o.chosen, "why": o.why,
                    })).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
                "repo": b.repo.as_ref().map(|r| r.display().to_string()),
                "report": b.report.as_ref().map(|r| serde_json::json!({
                    "outcome": r.outcome, "pr": r.pr, "met": r.met, "total": r.total,
                })),
            })
        })
        .collect()
}

/// A Mars bridge answered: is it this one?
///
/// It used to be enough that one did. Then two machines on one ngrok account printed links to the
/// same address, the check passed on both, and one of them was unreachable for a day with every
/// local reading green.
fn whose_bridge(r: &ureq::Response, base: &str) -> Result<(), TunnelFault> {
    let me = crate::session::machine_id();
    let behind = holds_address(default_port(), base) == Some(false);
    match r.header(MACHINE_HEADER) {
        Some(m) if m == me => Ok(()),
        Some(m) => Err(TunnelFault {
            why: format!("that URL is answered by another machine's bridge ({m}), not this one ({me})"),
            remedy: vec![
                "   Both machines are using one address and it leads to the other one, so a link".into(),
                "   printed here cannot work. Upgrade Mars on both and restart both bridges — they".into(),
                "   then share the address — or give this machine its own:  mars pair --own-ngrok".into(),
            ],
        }),
        // No name in the answer is a bridge from before bridges said who they were. Holding the
        // address, that is this machine's own bridge, not yet restarted. Behind it, it is the
        // holder — and a holder that old has no rule to pass anything on with.
        None if behind => Err(TunnelFault {
            why: "the machine that holds this address runs a Mars from before machines could share one, so nothing sent here reaches this machine".into(),
            remedy: vec![
                "   Upgrade Mars on that machine and restart its bridge (`mars upgrade`, then".into(),
                "   `mars pair`), or give this machine its own address:  mars pair --own-ngrok".into(),
            ],
        }),
        None => Ok(()),
    }
}

fn not_passed_on() -> TunnelFault {
    TunnelFault {
        why: "this address is held by another agent on the same ngrok account, and it is not passing this machine's traffic on".into(),
        remedy: vec![
            "   If the holder is one of your machines, upgrade Mars there and restart its bridge.".into(),
            "   If it is another service, this machine needs its own address:  mars pair --own-ngrok".into(),
        ],
    }
}

/// Only the faults that mean THIS LINK LEADS SOMEWHERE ELSE.
///
/// Silence from here proves nothing (a hairpin fails behind a VPN while phones connect), which is
/// why a start never refuses on it. An answer from the wrong place is different: it is an answer,
/// it has been to the edge and back, and it says the link on screen cannot work.
fn answered_elsewhere(base: &str) -> Option<TunnelFault> {
    let probe = format!("{}/ws", base.trim_end_matches('/'));
    let r = match ureq::get(&probe).timeout(Duration::from_secs(6)).call() {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(_) => return None,
    };
    if r.header(BRIDGE_HEADER).is_some() {
        return whose_bridge(&r, base).err();
    }
    (holds_address(default_port(), base) == Some(false)).then(not_passed_on)
}

fn tunnel_answers(base: &str) -> Result<(), TunnelFault> {
    let ours = |r: &ureq::Response| r.header(BRIDGE_HEADER).is_some();
    // The socket's own path, not the root: on a domain shared by path, `/ws` is the one route
    // guaranteed to reach the bridge, and the root belongs to whatever else lives there.
    let probe = format!("{}/ws", base.trim_end_matches('/'));
    match ureq::get(&probe).timeout(Duration::from_secs(6)).call() {
        Ok(r) if ours(&r) => whose_bridge(&r, base),
        // A status code is still an answer, and our own bridge may legitimately return one.
        Err(ureq::Error::Status(_, r)) if ours(&r) => whose_bridge(&r, base),
        // Behind a shared address, an answer that is not a bridge at all is the holder's side
        // failing to pass this machine's traffic on — not this machine's tunnel.
        Ok(_) | Err(ureq::Error::Status(_, _)) if holds_address(default_port(), base) == Some(false) => Err(not_passed_on()),
        // Something is there but did not identify itself. Two very different causes, and naming
        // both is what keeps this from being ignored: a bridge older than this header looks
        // exactly like ngrok's edge answering for a bridge that has gone.
        Ok(_) | Err(ureq::Error::Status(_, _)) => Err(TunnelFault {
            why: concat!(
                "that URL answers, but not as this bridge — if you have just upgraded, the running ",
                "bridge predates this check and only needs restarting; otherwise ngrok's edge is up ",
                "and the agent is no longer attached to it",
            )
            .into(),
            remedy: restart_remedy(),
        }),
        Err(e) => {
            let msg = e.to_string();
            // A TLS failure is not a silent host. The connection was accepted and then the
            // handshake did not complete, which means something answered — so the "it may be
            // asleep" reading is already excluded before we ask who.
            let tls = ["tls", "handshake", "certificate", "corrupt", "InvalidContentType", "version number"]
                .iter()
                .any(|k| msg.to_ascii_lowercase().contains(&k.to_ascii_lowercase()));
            let host = host_of(base);
            if tls {
                if let Some(by) = host.as_deref().and_then(intercepted_by) {
                    return Err(TunnelFault {
                        why: format!(
                            "this tunnel is being blocked on your network — `{by}` answers for it \
                             instead of ngrok"
                        ),
                        remedy: vec![
                            "   The tunnel itself is fine: the agent is connected and the session is up.".into(),
                            "   Something on the path (router or ISP) inspects TLS, sees an ngrok".into(),
                            "   hostname and replies in plaintext, so the handshake never completes.".into(),
                            "".into(),
                            "   RESTARTING WILL NOT HELP — a new tunnel gets a new ngrok name and the".into(),
                            "   same block. What does work:".into(),
                            "     · this machine     mars attach '<link>'   no tunnel involved".into(),
                            // Only when this bridge can actually serve the app; otherwise it is a
                            // remedy the reader cannot take, offered at their least patient moment.
                            "     · same wifi        `mars qr` — a LAN link, which never leaves the network".into(),
                            "     · a phone          turn wifi off; cellular is a different network".into(),
                            "     · everywhere       allow ngrok on the router, or use a custom domain".into(),
                        ]
                        .into_iter()
                        .filter(|l: &String| serves_app() || !l.contains("mars qr"))
                        .collect(),
                    });
                }
                return Err(TunnelFault {
                    why: format!("the tunnel host accepted the connection but TLS did not complete ({msg})"),
                    remedy: vec![
                        "   Something answered and then failed to speak TLS, so the tunnel is".into(),
                        "   reachable and the fault is on the path — a filter, a proxy, or a captive".into(),
                        "   portal. Restarting the tunnel does not address any of those.".into(),
                        "   `mars attach '<link>'` works on this machine regardless.".into(),
                    ],
                });
            }
            Err(TunnelFault { why: format!("the tunnel did not answer ({msg})"), remedy: restart_remedy() })
        }
    }
}

/// What to print when a probe fails.
fn tunnel_warning(f: &TunnelFault) -> String {
    let mut out = vec![String::new(), format!("⚠  {}.", f.why)];
    out.extend(f.remedy.iter().cloned());
    out.push(String::new());
    out.join("\n")
}

/// One tunnel as ngrok's local API reports it: where it is reachable and what it forwards to.
#[derive(Debug, Clone, PartialEq)]
pub struct NgrokTunnel {
    pub public_url: String,
    pub addr: String,
}

/// What the ngrok agent(s) on this machine are doing, as far as the bridge is concerned.
#[derive(Debug, Clone, PartialEq)]
pub enum TunnelState {
    /// No agent answered on any address we look at.
    None,
    /// A tunnel that forwards to THIS bridge's port (and matches the pinned domain, if any).
    Ours(String),
    /// An agent is up, but no tunnel it carries is ours. `addrs` is where they forward;
    /// `port_match` is a tunnel that does reach the bridge port but sits on a host other than the
    /// pinned domain — the one case where the fix is a `--domain`, not an account.
    Foreign { api: String, addrs: Vec<String>, port_match: Option<String> },
}

/// The agent API addresses we consult, in order. `MARS_NGROK_API` pins exactly one; otherwise
/// 4040 and the next few ports, because ngrok moves a second agent's API up by one when 4040 is
/// already taken — so a machine with a foreign agent on 4040 has Mars's own agent on 4041.
fn ngrok_api_candidates() -> Vec<String> {
    if let Some(api) = std::env::var("MARS_NGROK_API").ok().filter(|a| !a.trim().is_empty()) {
        return vec![api.trim().trim_end_matches('/').to_string()];
    }
    (4040..=4044).map(|p| format!("http://127.0.0.1:{p}")).collect()
}

/// `GET /api/tunnels` on one agent. `None` when nothing answers there; `Some(vec![])` when an
/// agent answers with no tunnels.
fn read_ngrok_agent(api: &str) -> Option<Vec<NgrokTunnel>> {
    let hostport = api.split("://").last()?.trim_end_matches('/');
    let (host, port) = hostport.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let mut stream = TcpStream::connect((host, port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(3))).ok();
    stream
        .write_all(format!("GET /api/tunnels HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n\r\n").as_bytes())
        .ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or(&raw);
    Some(parse_ngrok_tunnels(body))
}

/// Pure: the tunnels in an `/api/tunnels` body. Tolerant of an agent whose JSON is not what we
/// expect — an unparseable body is an agent with no tunnels we can name, not a crash.
pub fn parse_ngrok_tunnels(body: &str) -> Vec<NgrokTunnel> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else { return vec![] };
    v.get("tunnels")
        .and_then(|t| t.as_array())
        .map(|ts| {
            ts.iter()
                .filter_map(|t| {
                    let public_url = t.get("public_url")?.as_str()?.trim_end_matches('/').to_string();
                    let addr = t.get("config").and_then(|c| c.get("addr")).and_then(|a| a.as_str()).unwrap_or("").to_string();
                    Some(NgrokTunnel { public_url, addr })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Pure: does this tunnel forward to the bridge on `port`? ngrok writes `config.addr` as
/// `http://localhost:8787`, `localhost:8787`, `127.0.0.1:8787` or a bare `8787` depending on how
/// the agent was started, so compare host and port rather than strings.
pub fn tunnel_is_ours(t: &NgrokTunnel, port: u16, domain: Option<&str>) -> bool {
    let hostport = t.addr.split("://").last().unwrap_or(&t.addr).trim_end_matches('/');
    let (host, p) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => ("localhost", hostport),
    };
    let local = matches!(host, "" | "localhost" | "127.0.0.1" | "[::1]" | "::1" | "0.0.0.0");
    if !(local && p.parse::<u16>().ok() == Some(port)) {
        return false;
    }
    match domain {
        // A pinned domain is a promise about WHICH tunnel; a tunnel on some other host is not it,
        // however correct its upstream.
        Some(d) => {
            let want = d.split("://").last().unwrap_or(d).trim_end_matches('/');
            host_of(&t.public_url).as_deref() == Some(want)
        }
        None => true,
    }
}

/// Pure: the one tunnel to use, if any. https beats http; a pinned domain must match.
///
/// One more shape counts: an `.internal` endpoint to the bridge port, on an agent that also
/// serves the pinned domain. That is a host sharing its one public domain by path — ngrok's free
/// plan has exactly one domain and no random URLs, so a host whose domain already fronts a service
/// has no other way in. A traffic policy on the public endpoint forwards the bridge's paths to the
/// internal one, and the public URL is the pinned domain. Nothing here can see the policy, which
/// is why `tunnel_answers` asks from outside before anyone trusts it.
pub fn pick_tunnel(tunnels: &[NgrokTunnel], port: u16, domain: Option<&str>) -> Option<String> {
    let internal = |t: &NgrokTunnel| host_of(&t.public_url).is_some_and(|h| h.ends_with(".internal"));
    let mut ours: Vec<&NgrokTunnel> = tunnels.iter().filter(|t| tunnel_is_ours(t, port, domain) && !internal(t)).collect();
    ours.sort_by_key(|t| !t.public_url.starts_with("https://"));
    if let Some(t) = ours.first() {
        return Some(t.public_url.clone());
    }
    let pinned = bare_host(domain?);
    let behind = tunnels.iter().any(|t| tunnel_is_ours(t, port, None) && internal(t));
    let fronted = tunnels.iter().any(|t| host_of(&t.public_url).as_deref() == Some(pinned.as_str()));
    (behind && fronted).then(|| format!("https://{pinned}"))
}

/// Look at every agent we know how to find and say what it means for this bridge.
///
/// This used to be "the first `public_url` on :4040", which is only right on a machine where the
/// only ngrok agent is ours. On a host that already runs ngrok for something else, that adopted
/// the other service's tunnel: the QR pointed a phone at an unrelated app, `--check` said the
/// bridge was live and not live in the same breath, and the remedy told the user to stop an agent
/// Mars never started. Ownership is the upstream address — nothing else about a tunnel says whose
/// it is.
fn tunnel_state() -> TunnelState {
    let port = default_port();
    let domain = std::env::var("MARS_NGROK_DOMAIN").ok().filter(|d| !d.trim().is_empty()).or_else(ngrok_domain);
    if reach_is_tailscale() {
        return tailscale_running_base(port).map(TunnelState::Ours).unwrap_or(TunnelState::None);
    }
    let me = crate::session::machine_id();
    let private = private_url(&me);
    let mut foreign: Option<TunnelState> = None;
    for api in ngrok_api_candidates() {
        let Some(tunnels) = read_ngrok_agent(&api) else { continue };
        // Behind a shared address: the agent lists only the private endpoint, and the address
        // itself is what the bridge announced when it started.
        if tunnels.iter().any(|t| t.public_url == private && tunnel_is_ours(t, port, None)) {
            if let Some(base) = announced_base().filter(|b| b.ends_with(&machine_route(&me))) {
                return TunnelState::Ours(base);
            }
        }
        if let Some(url) = pick_tunnel(&tunnels, port, domain.as_deref()) {
            // Holding the address: a link names the machine if the bridge started with the rule.
            let shared = shared_base(&url, &me);
            return TunnelState::Ours(if announced_base().as_deref() == Some(shared.as_str()) { shared } else { url });
        }
        if foreign.is_none() {
            foreign = Some(TunnelState::Foreign {
                api,
                addrs: tunnels.iter().map(|t| t.addr.clone()).filter(|a| !a.is_empty()).collect(),
                port_match: pick_tunnel(&tunnels, port, None)
                    .or_else(|| tunnels.iter().find(|t| tunnel_is_ours(t, port, None)).map(|t| t.public_url.clone())),
            });
        }
    }
    foreign.unwrap_or(TunnelState::None)
}

/// A foreign agent, in one line a reader can act on. Never "stop it": it is not ours to stop.
fn foreign_agent_note(api: &str, addrs: &[String], port_match: Option<&str>) -> String {
    let port = default_port();
    if let Some(url) = port_match.filter(|u| host_of(u).is_some_and(|h| h.ends_with(".internal"))) {
        let public: Vec<String> = addrs_hosts(api);
        return format!(
            "the ngrok agent at {api} has an internal endpoint for 127.0.0.1:{port} ({url}). Pin the \
             public domain whose traffic policy forwards to it: `mars pair --domain <host>`{}.",
            if public.is_empty() { String::new() } else { format!(" (this agent serves {})", public.join(", ")) }
        );
    }
    if let Some(url) = port_match {
        let host = host_of(url).unwrap_or_else(|| url.to_string());
        let pinned = std::env::var("MARS_NGROK_DOMAIN").ok().or_else(ngrok_domain).unwrap_or_default();
        return format!(
            "the ngrok agent at {api} has an endpoint for 127.0.0.1:{port} at {url}, but the pinned \
             domain is {pinned}, so Mars will not use it. To use that endpoint: `mars pair --domain {host}`."
        );
    }
    let what = if addrs.is_empty() { "no tunnels".to_string() } else { addrs.join(", ") };
    if let Some(cfg) = own_ngrok_config() {
        return format!(
            "another ngrok agent is running at {api} (forwarding to {what}) — it is not Mars's and is \
             left alone. Rover has its own ngrok account ({cfg}), and `mars pair` starts its own agent with it."
        );
    }
    let hosts = addrs_hosts(api);
    if hosts.iter().any(|h| is_free_dev_domain(h)) {
        return format!(
            "{} — it is not Mars's and is left alone. Rover needs an ngrok account of its own: `mars pair` \
             in a terminal asks for a free account's authtoken the first time, or run `mars pair --own-ngrok`.",
            free_plan_reason(api, &hosts)
        );
    }
    if attach_allowed() {
        return format!(
            "another ngrok agent is running at {api} (forwarding to {what}) — it is not Mars's, and \
             Mars will not use its tunnels. `mars pair` adds one endpoint of its own to that agent \
             ({name} → 127.0.0.1:{port}) and removes it when the bridge stops; the agent's own \
             endpoints, config and process are left alone. MARS_NGROK_ATTACH=0 starts a separate \
             agent instead.",
            name = attach_name(port)
        );
    }
    separate_agent_note(api, &what)
}

fn addrs_hosts(api: &str) -> Vec<String> {
    read_ngrok_agent(api)
        .unwrap_or_default()
        .iter()
        .filter_map(|t| host_of(&t.public_url))
        .filter(|h| !h.ends_with(".internal"))
        .collect()
}

fn separate_agent_note(api: &str, what: &str) -> String {
    let port = default_port();
    format!(
        "another ngrok agent is running at {api} (forwarding to {what}) — it is not Mars's, and Mars \
         will not use its tunnels. `mars pair` starts its own agent; on a free plan that needs a free \
         agent slot or a domain to spare (`mars pair --own-ngrok` gives Rover a free account of its \
         own), or add an endpoint for 127.0.0.1:{port} to that agent's config and Mars will adopt it."
    )
}

/// The stable domain the bridge is pinned to, if any: the per-run env override, then config.
fn pinned_domain() -> Option<String> {
    std::env::var("MARS_NGROK_DOMAIN")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .or_else(ngrok_domain)
        .filter(|d| !d.trim().is_empty())
}

// RIDE THE AGENT THAT IS ALREADY THERE.
//
// A free ngrok account gets one agent session, so on a host where a service already runs ngrok
// the bridge's own agent cannot come up at all: it waits 25 seconds and dies, and the only
// remedies Mars could offer were a second account or editing — and restarting — somebody else's
// production service. But one agent carries many endpoints, and its local API will add one at
// runtime. That needs no second session, no config edit and no restart, and it leaves every
// existing endpoint exactly as it was.
//
// What it must never do is share a hostname. With endpoint pooling on, two endpoints on one URL
// split its traffic between their upstreams — half of somebody's webhooks delivered to a terminal
// bridge, and half the phone's frames to their app. So a pinned domain the agent already serves
// is refused before the request is made, and without a pin the agent picks the host.

/// The name of the one endpoint Mars adds to an agent it did not start. Ownership is still the
/// upstream (`tunnel_is_ours`); the name is how the bridge removes exactly its own and nothing else.
pub fn attach_name(port: u16) -> String {
    format!("mars-{port}")
}

fn attach_allowed() -> bool {
    !matches!(
        std::env::var("MARS_NGROK_ATTACH").ok().as_deref().map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "off" | "no" | "false")
    )
}

fn bare_host(d: &str) -> String {
    d.split("://").last().unwrap_or(d).trim_end_matches('/').to_string()
}

/// Pure: the `POST /api/tunnels` body. Inspection off: the agent is somebody else's, and its
/// request inspector is no place for the bridge's traffic.
pub fn attach_request(port: u16, domain: Option<&str>) -> serde_json::Value {
    let mut v = serde_json::json!({
        "name": attach_name(port),
        "addr": format!("127.0.0.1:{port}"),
        "proto": "http",
        "inspect": false,
    });
    if let Some(d) = domain {
        v["domain"] = serde_json::json!(bare_host(d));
    }
    v
}

/// Pure: the public URL from the agent's answer, or the agent's own words for why not.
pub fn parse_attach_response(body: &str) -> std::result::Result<String, String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        let head: String = body.chars().take(160).collect();
        return Err(format!("the agent answered with something other than JSON: {head}"));
    };
    if let Some(u) = v.get("public_url").and_then(|u| u.as_str()).filter(|u| u.starts_with("http")) {
        return Ok(u.trim_end_matches('/').to_string());
    }
    let msg = v.get("msg").and_then(|m| m.as_str()).unwrap_or("no reason given");
    match v.get("details").and_then(|d| d.get("err")).and_then(|e| e.as_str()) {
        Some(err) if !err.is_empty() => Err(format!("{msg}: {}", err.trim())),
        _ => Err(msg.to_string()),
    }
}

/// Pure: would a pinned domain land on a host one of these tunnels already serves?
pub fn domain_collides(tunnels: &[NgrokTunnel], domain: &str) -> bool {
    let want = bare_host(domain);
    tunnels.iter().any(|t| host_of(&t.public_url).as_deref() == Some(want.as_str()))
}

/// Add the bridge's endpoint to the agent at `api`. Returns its public URL.
pub fn attach_tunnel(api: &str, port: u16, domain: Option<&str>) -> std::result::Result<String, String> {
    let tunnels = read_ngrok_agent(api).ok_or_else(|| format!("the agent at {api} stopped answering"))?;
    if let Some(url) = pick_tunnel(&tunnels, port, domain) {
        return Ok(url);
    }
    if let Some(d) = domain {
        if domain_collides(&tunnels, d) {
            return Err(format!(
                "the pinned domain {} is already served by the agent at {api}; Mars will not share \
                 a hostname with another service — pin a different domain or drop the pin",
                bare_host(d)
            ));
        }
    }
    let resp = ureq::post(&format!("{api}/api/tunnels"))
        .timeout(Duration::from_secs(20))
        .send_json(attach_request(port, domain));
    let body = match resp {
        Ok(r) => r.into_string().map_err(|e| e.to_string())?,
        Err(ureq::Error::Status(_, r)) => r.into_string().map_err(|e| e.to_string())?,
        Err(e) => return Err(e.to_string()),
    };
    let url = parse_attach_response(&body)?;
    if domain_collides(&tunnels, &url) {
        detach_tunnel(api, port);
        return Err(format!(
            "the agent put the bridge on {url}, a host it already serves for another service — \
             removed at once. On ngrok's free plan the account's one domain is the only hostname"
        ));
    }
    crate::session::debug_log(&format!("[rover] attached {} to the ngrok agent at {api}: {url}", attach_name(port)));
    Ok(url)
}

/// Remove the endpoint Mars added — only if the one by that name still forwards to the bridge.
pub fn detach_tunnel(api: &str, port: u16) {
    let at = format!("{api}/api/tunnels/{}", attach_name(port));
    let Ok(r) = ureq::get(&at).timeout(Duration::from_secs(3)).call() else { return };
    let Ok(body) = r.into_string() else { return };
    let ours = parse_ngrok_tunnels(&format!("{{\"tunnels\":[{body}]}}"))
        .first()
        .is_some_and(|t| tunnel_is_ours(t, port, None));
    if ours {
        let _ = ureq::delete(&at).timeout(Duration::from_secs(5)).call();
        crate::session::debug_log(&format!("[rover] detached {} from the ngrok agent at {api}", attach_name(port)));
    }
}

/// For a bridge riding a foreign agent: remove the endpoint on the way out, and put it back if the
/// agent loses it. Runtime endpoints are not in the agent's config, so a restart of that service
/// drops ours while the bridge keeps running and the phone's socket goes nowhere.
fn keep_attached(api: String, port: u16, session: String, mut base: String) {
    let term = crate::sys::proc::watch_terminate();
    let heal = Duration::from_secs(crate::tuning::load().rover_tunnel_heal_secs);
    thread::spawn(move || {
        let mut last = Instant::now();
        let mut gone_logged = false;
        loop {
            thread::sleep(Duration::from_millis(250));
            let sig = term.load(std::sync::atomic::Ordering::SeqCst);
            if sig != 0 {
                detach_tunnel(&api, port);
                std::process::exit(128 + sig);
            }
            if heal.is_zero() || last.elapsed() < heal {
                continue;
            }
            last = Instant::now();
            let domain = pinned_domain();
            let Some(tunnels) = read_ngrok_agent(&api) else {
                if !gone_logged {
                    crate::session::debug_log(&format!("[rover] the ngrok agent at {api} is not answering — waiting for it"));
                    gone_logged = true;
                }
                continue;
            };
            gone_logged = false;
            if pick_tunnel(&tunnels, port, domain.as_deref()).is_some() {
                continue;
            }
            match attach_tunnel(&api, port, domain.as_deref()) {
                Ok(url) if url == base => println!("  tunnel restored on the ngrok agent at {api}"),
                Ok(url) => {
                    println!("  tunnel restored on the ngrok agent at {api}, at a NEW URL — paired phones need to re-scan:");
                    if let Ok(link) = pair_link(&session, &url, "rover") {
                        println!("  {link}");
                    }
                    if let Some(h) = crate::sys::paths::home_dir() {
                        let _ = std::fs::write(h.join(".mars/serve.url"), format!("{}/ws", url.replacen("https://", "wss://", 1)));
                    }
                    base = url;
                }
                Err(why) => crate::session::debug_log(&format!("[rover] could not restore the tunnel on {api}: {why}")),
            }
        }
    });
}

fn running_tunnel_url() -> Option<String> {
    match tunnel_state() {
        TunnelState::Ours(url) => Some(url),
        _ => None,
    }
}

/// Print the pairing QR for a bridge that's already live: read its tunnel URL from ngrok and the
/// persisted token, and render the QR. `reset` tailors the message (after a token rotation).
fn reprint_running(session: &str, reset: bool) -> Result<()> {
    // NAME THE STATE, AND THE COMMAND THAT LEAVES IT.
    //
    // This said "the tunnel URL couldn't be read — see the log", which describes the symptom and
    // sends you somewhere else to work out the cause. The usual cause is one thing and it is
    // knowable from here: the ngrok agent has gone while the bridge kept running, so there is a
    // bridge on the port with nothing behind it, and `mars pair` will not start a tunnel while a
    // bridge holds the socket. Hit it by killing ngrok on its own — which is exactly what someone
    // does when they are trying to make the tunnel come back with new settings.
    //
    // The remedy is the bridge's pid, so print the pid.
    let base = match tunnel_state() {
        TunnelState::Ours(b) => b,
        // The agent on the API port belongs to somebody else. The old message blamed the bridge
        // and told the reader to restart it, which would not have helped and would have cost a
        // tunnel that was never ours.
        TunnelState::Foreign { api, addrs, port_match } => {
            let port = default_port();
            let hosts = addrs_hosts(&api);
            let own = own_ngrok_config().is_some();
            if own || std::env::var_os(SETUP_ENV).is_some() || hosts.iter().any(|h| is_free_dev_domain(h)) {
                let who = crate::sys::proc::listener_pid(port).map(|p| format!("kill {p}")).unwrap_or_else(|| "stop the bridge".into());
                let then = if std::env::var_os(SETUP_ENV).is_some() { "mars pair --own-ngrok" } else { "mars pair" };
                anyhow::bail!(
                    "the bridge on :{port} has no tunnel of its own, and it cannot be given one while it runs. \
                     Restart it and `{then}` brings up {}:  {who} && {then}",
                    if own { "Rover's own ngrok agent" } else { "a tunnel, asking for Rover's own ngrok account first" }
                );
            }
            match (attach_allowed() && port_match.is_none()).then(|| attach_tunnel(&api, port, pinned_domain().as_deref())) {
                Some(Ok(url)) => {
                    println!("  the bridge on :{port} had no tunnel — added {} to the ngrok agent at {api}", attach_name(port));
                    url
                }
                Some(Err(why)) => anyhow::bail!(
                    "the bridge on :{port} has no tunnel of its own, and the ngrok agent at {api} refused one: {why}"
                ),
                None => anyhow::bail!("the bridge on :{port} has no tunnel of its own — {}", foreign_agent_note(&api, &addrs, port_match.as_deref())),
            }
        }
        TunnelState::None => {
            let port = default_port();
            let who = crate::sys::proc::listener_pid(port)
                .map(|p| format!("kill {p}"))
                .unwrap_or_else(|| "stop the bridge".into());
            anyhow::bail!(
                "the bridge on :{port} has no tunnel — ngrok is not answering on \
                 {}.\n  \
                 A bridge holds the port, so `mars pair` will not start a replacement while it \
                 runs.\n  \
                 Restart it and the tunnel comes with it:  {who} && mars pair\n  \
                 (If that is not what you expected, ~/.mars/serve-agent.log has the bridge's own \
                 account.)",
                ngrok_api_candidates().join(" / ")
            )
        }
    };
    // Before the QR, not after: a code printed under a warning still gets scanned.
    let tunnel_fault = tunnel_answers(&base).err();
    if let Some(why) = &tunnel_fault {
        println!("{}", tunnel_warning(why));
    }

    // BOTH DOORS, WITH WHAT IS WRONG WITH EACH.
    //
    // This printed one link — the tunnel — under a heading that said "on your phone, scan the
    // code below", while the LAN link lived behind a different command entirely. So on a network
    // that blocks ngrok the screen offered exactly one way in, it did not work, and the way that
    // did work was not on the screen. Choosing between them is the reader's decision, and a
    // decision needs both options in front of it.
    //
    // The caveats are measured, not generic: the tunnel line reports the probe that just ran, and
    // the LAN line reports whether this bridge is actually bound to the network.
    let app_url = pair_link(session, &base, "rover")?;
    // Offered only when both halves are true: the bridge accepts from the network AND it has an
    // app to hand over. Either one alone is a link that connects to nothing a person can use.
    let lan = (!std::env::var_os("MARS_BRIDGE_LOOPBACK").is_some() && serves_app())
        .then(|| lan_pair_url(session).ok())
        .flatten();

    // The QR is for a phone, so it encodes whichever door a phone can currently walk through. A
    // code that scans cleanly onto a blocked address is worse than no code: it looks like the
    // machine is broken rather than the network.
    // If the tunnel is blocked and there is no LAN app, the QR necessarily points at something
    // that will not work — but the tunnel link at least fails HONESTLY, with a network error,
    // rather than rendering a stub that looks like Rover is broken.
    let (qr_url, qr_note) = match (&tunnel_fault, &lan) {
        (Some(_), Some(l)) => (l.clone(), "the LAN link — the tunnel link does not reach this machine right now"),
        _ => (app_url.clone(), "the tunnel link — works from any network"),
    };

    print_wordmark();
    println!();
    print_qr(&qr_url);
    println!();
    if reset {
        println!("  \x1b[38;5;208mRover\x1b[0m — QR reset · session \x1b[1m{session}\x1b[0m");
        println!("  connected phones drop within ~1s · scan this to reconnect");
    } else {
        println!("  \x1b[38;5;208mRover\x1b[0m — your sessions, on a screen  ·  session \x1b[1m{session}\x1b[0m");
        println!();
        println!("  \x1b[1mOn this machine\x1b[0m      mars pair --open        opens a browser, already paired");
        println!("  \x1b[38;5;244mthe QR above is {qr_note}\x1b[0m");
        print_scope_line();
        println!();
    }

    // Ordered by what works from here. The one that cannot connect right now still gets printed,
    // because "this machine is reachable, just not from this network" is a fact worth having.
    // A fault is not always the network: the commonest one now is another machine answering the
    // address. The warning above names which; this line only must not contradict it.
    let tunnel_caveat = match &tunnel_fault {
        Some(_) => "\x1b[38;5;208mdoes not reach this machine right now · see above\x1b[0m",
        None => "\x1b[38;5;244many network, any device\x1b[0m",
    };
    let lan_caveat = "\x1b[38;5;244msame wifi only · never leaves your network\x1b[0m";
    let mut doors: Vec<(&str, String, &str)> = Vec::new();
    if let Some(l) = &lan {
        doors.push(("same wifi", l.clone(), lan_caveat));
    }
    doors.push(("anywhere ", app_url.clone(), tunnel_caveat));
    if tunnel_fault.is_none() {
        doors.reverse(); // a working tunnel is the better default; lead with it
    }
    for (label, url, caveat) in doors {
        println!("  \x1b[1m{label}\x1b[0m  {caveat}");
        println!("  {url}");
        println!();
    }
    // NO LABELLED ABSENCE ANY MORE. A missing door used to explain itself and name the variable
    // that would summon it, which is right for a feature that is merely unconfigured and wrong for
    // one that is not shipped. The LAN route needs a locally built bundle, so it is a development
    // convenience rather than a product surface — and telling every reader how to chase it sends
    // them after a build they have no reason to have. It appears when it works and is silent when
    // it does not; the tunnel is the door.
    Ok(())
}

/// `mars serve --reset`: rotate the pairing token and disconnect every connected phone. The live
/// bridge re-reads the token each second and drops sockets whose token no longer matches;
/// reconnecting phones present the stale token and are refused, so a fresh scan is required. The
/// tunnel and its URL are untouched.
pub fn reset_main(session_arg: Option<String>) -> Result<()> {
    let session = resolve_session(session_arg)?;
    write_token(&mint_token()?);
    crate::push::forget_all();
    if running_tunnel_url().is_some() {
        reprint_running(&session, true)
    } else {
        println!("Pairing token rotated. No bridge is running — start one with `mars serve`.");
        Ok(())
    }
}

/// Start an ngrok tunnel to the local bridge; returns the child (kept alive for the process
/// lifetime), the public https base URL, and — when the tunnel rides another agent — that agent's
/// API. We use ngrok, not cloudflared quick tunnels: the latter currently 502 the WebSocket
/// UPGRADE (HTTP proxies fine, the socket fails), and the whole Rover bridge is one long-lived
/// WebSocket. Requires `ngrok` on PATH with an authtoken.
///
/// If a domain is pinned (`--domain`, or `MARS_NGROK_DOMAIN`), we pin the tunnel to it with
/// `--url`, so the public URL — and therefore the paired phone's stored endpoint and the QR — stay
/// identical across every restart.
/// Set to the base URL this bridge is already reachable at — `https://box-8787.example.dev`, or
/// `http://127.0.0.1:8787` on the machine itself. With it set Mars starts NO tunnel.
///
/// A hosted machine is given a public address by its provider, so a tunnel there is a second
/// route to a door that is already open, plus an account nobody should have to create. The
/// pairing token is unchanged: the address was never the lock.
pub const DIRECT_ENV: &str = "MARS_BRIDGE_BASE";

pub fn direct_base() -> Option<String> {
    let b = std::env::var(DIRECT_ENV).ok()?;
    let b = b.trim().trim_end_matches('/');
    (b.starts_with("https://") || b.starts_with("http://")).then(|| b.to_string())
}

/// The WebSocket address for a base URL, keeping its security: `https` → `wss`, `http` → `ws`.
pub fn ws_endpoint(base: &str) -> String {
    let b = base.trim_end_matches('/');
    let b = if let Some(rest) = b.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = b.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        b.to_string()
    };
    format!("{b}/ws")
}

fn start_tunnel(local_port: u16) -> Result<(Option<std::process::Child>, String, Option<String>)> {
    if let Some(base) = direct_base() {
        crate::session::debug_log(&format!("[rover] direct bridge at {base} — no tunnel"));
        return Ok((None, base, None));
    }
    if reach_is_tailscale() {
        return tailscale_base(local_port).map(|base| (None, base, None));
    }
    // ADOPT before spawning. A bridge that died (or exec-replaced itself) can leave its ngrok
    // child running with the tunnel intact — in which case a fresh spawn collides with it, which
    // serially killed every bridge restart one night. If a live agent already fronts a tunnel TO
    // THIS PORT, use it — and only then. An agent forwarding anywhere else is somebody else's;
    // adopting it once sent a phone to an unrelated app and told the user to stop a production
    // service.
    let pinned = pinned_domain();
    let own = own_ngrok_config();
    let has_own = own.is_some() || std::env::var("NGROK_AUTHTOKEN").is_ok_and(|t| !t.trim().is_empty());
    let setup_asked = std::env::var_os(SETUP_ENV).is_some();
    let mut taken: Option<String> = None;
    let foreign = match tunnel_state() {
        TunnelState::Ours(url) => {
            crate::session::debug_log(&format!("[rover] adopting the running ngrok tunnel {url}"));
            return Ok((None, adopt_front(local_port, url), None));
        }
        TunnelState::Foreign { api, addrs, port_match } => {
            crate::session::debug_log(&format!("[rover] not using a foreign ngrok agent's tunnels at {api} ({})", addrs.join(", ")));
            if !has_own {
                let hosts = addrs_hosts(&api);
                // A free account has one domain and no random URLs, so when that domain already
                // fronts a service there is nothing to attach and nothing for a second agent on
                // the same account to serve. Asking anyway would only send a doomed request to
                // somebody's production agent.
                if hosts.iter().any(|h| is_free_dev_domain(h)) {
                    taken = Some(free_plan_reason(&api, &hosts));
                } else if !setup_asked && attach_allowed() && port_match.is_none() {
                    match attach_tunnel(&api, local_port, pinned.as_deref()) {
                        Ok(url) => return Ok((None, url, Some(api))),
                        Err(why) => crate::session::debug_log(&format!("[rover] could not attach to {api}: {why}")),
                    }
                }
            }
            Some((api, addrs, port_match))
        }
        TunnelState::None => None,
    };
    if setup_asked {
        return own_ngrok_setup(local_port, taken.as_deref()).map(|(c, u)| (Some(c), u, None));
    }
    if let Some(why) = taken {
        return account_or_explain(local_port, &why);
    }
    match spawn_shared(local_port, pinned.as_deref(), own.as_deref()) {
        Ok((child, base)) => Ok((Some(child), base, None)),
        // Next to another agent, a failure on the machine's default account is the case a second
        // account fixes. Offer it rather than describing it.
        Err(f) if foreign.is_some() && !has_own => {
            let (api, addrs, _) = foreign.expect("checked");
            let what = if addrs.is_empty() { "no tunnels".to_string() } else { addrs.join(", ") };
            account_or_explain(local_port, &format!("{} — and the agent at {api} (forwarding to {what}) is using this account", f.explain()))
        }
        Err(f) => Err(anyhow!("{}", f.explain())),
    }
}

/// Set by `mars pair --own-ngrok`: run the account setup even when nothing forces it.
pub const SETUP_ENV: &str = "MARS_NGROK_SETUP";

/// Ask for an account in a terminal; say exactly what to run anywhere else. A supervised bridge
/// has no one to ask, and a prompt nobody can answer is a hang.
fn account_or_explain(local_port: u16, why: &str) -> Result<(Option<std::process::Child>, String, Option<String>)> {
    if crate::sys::tty::is_stdin_tty() {
        return own_ngrok_setup(local_port, Some(why)).map(|(c, u)| (Some(c), u, None));
    }
    Err(anyhow!(
        "Rover needs an ngrok account of its own on this machine: {why}. Run `mars pair --own-ngrok` \
         in a terminal once — it takes a free account's authtoken and remembers it."
    ))
}

fn free_plan_reason(api: &str, hosts: &[String]) -> String {
    format!(
        "this ngrok account is on the free plan, whose one domain ({}) already carries the agent at {api}",
        hosts.join(", ")
    )
}

/// Pure: a host on ngrok's free plan. That plan's only domain is its assigned dev domain.
pub fn is_free_dev_domain(host: &str) -> bool {
    let h = bare_host(host);
    h.ends_with(".ngrok-free.app") || h.ends_with(".ngrok-free.dev")
}

/// Why an agent Mars started did not bring a tunnel up.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnFail {
    pub code: Option<u32>,
    pub detail: String,
}

impl SpawnFail {
    pub fn explain(&self) -> String {
        explain_ngrok_error(self.code, &self.detail)
    }
}

/// Pure: ngrok's error, in words that say what to do about it.
pub fn explain_ngrok_error(code: Option<u32>, detail: &str) -> String {
    match code {
        Some(105 | 107 | 4018) => format!(
            "ngrok rejected the authtoken (ERR_NGROK_{}). Copy it again from \
             https://dashboard.ngrok.com/get-started/your-authtoken",
            code.unwrap_or_default()
        ),
        Some(108) => "this ngrok account already runs as many agents as its plan allows (ERR_NGROK_108)".into(),
        Some(18021) => "this ngrok account already has as many endpoints online as its plan allows \
                        (ERR_NGROK_18021). On the free plan that is three, and each machine sharing \
                        the account's address uses one, so three machines is the limit. Stop one, \
                        or give this machine an account of its own: mars pair --own-ngrok"
            .into(),
        Some(334) => "this account's domain is already online on another agent (ERR_NGROK_334). On the free \
                      plan an account has exactly one domain, so this account cannot give Rover one"
            .into(),
        // ngrok raises the oldest agent a free account may run; an agent started before that keeps
        // its session, so this shows up on the first restart after, not when the rule changed.
        Some(121) => format!(
            "this machine's ngrok is too old for this ngrok account (ERR_NGROK_121). Update it — \
             `ngrok update`, or a fresh install from https://ngrok.com/download — then run mars pair \
             again. ngrok said: {}",
            detail.split(" Please update").next().unwrap_or(detail)
        ),
        Some(c) => format!("ngrok refused the tunnel (ERR_NGROK_{c}): {detail}"),
        None => detail.to_string(),
    }
}

/// Pure: an `ERR_NGROK_<n>` in one line of ngrok's logfmt output, with the human part of its
/// `err="…"`. ngrok escapes newlines inside the value, and the code sits after them.
///
/// The value is read escape by escape, not cut at the first `"`: ngrok quotes inside it
/// (`version \"3.3.1\" is too old`), and cutting there left a server showing only
/// "Your ngrok-agent version \" — the one refusal whose fix is in the part that was dropped.
pub fn ngrok_error_in(line: &str) -> Option<SpawnFail> {
    let at = line.find("ERR_NGROK_")?;
    let digits: String = line[at + 10..].chars().take_while(|c| c.is_ascii_digit()).collect();
    let code = digits.parse().ok()?;
    let value = line.split_once("err=\"").map(|(_, v)| v).unwrap_or(line);
    let mut detail = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('r' | 'n') | None => break,
                Some(e) => detail.push(e),
            },
            _ => detail.push(c),
        }
    }
    Some(SpawnFail { code: Some(code), detail: detail.trim().to_string() })
}

/// Start an ngrok agent of Mars's own for the bridge. Returns as soon as the agent reports a URL,
/// or fails as soon as it reports an `ERR_NGROK_` — which on an account that cannot serve the
/// tunnel arrives in about a second, where waiting for a URL took 25.
fn spawn_agent(local_port: u16, domain: Option<&str>, config: Option<&str>, policy: Option<&std::path::Path>) -> std::result::Result<(std::process::Child, String), SpawnFail> {
    let fail = |detail: &str| SpawnFail { code: None, detail: detail.to_string() };
    // An explicit loopback upstream, so the agent's own API reports exactly the address
    // `tunnel_is_ours` looks for, and the next `mars pair` recognises this tunnel as Mars's.
    let mut args: Vec<String> = vec!["http".into(), format!("127.0.0.1:{local_port}")];
    if let Some(d) = domain {
        // Accept a bare host or a full https URL; ngrok's --url wants the scheme.
        let url = if d.contains("://") { d.to_string() } else { format!("https://{}", d.trim_end_matches('/')) };
        args.push("--url".into());
        args.push(url);
    }
    // A config of Mars's own, so a host whose default ngrok config belongs to another service can
    // give the bridge a different account and API port. NGROK_AUTHTOKEN needs no plumbing: ngrok
    // reads it from the environment the bridge inherits.
    if let Some(cfg) = config {
        args.push("--config".into());
        args.push(cfg.to_string());
    }
    if let Some(p) = policy {
        args.push("--traffic-policy-file".into());
        args.push(p.to_string_lossy().into_owned());
    }
    args.extend(["--log".into(), "stdout".into(), "--log-format".into(), "logfmt".into()]);
    let mut child = Command::new("ngrok")
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| fail("ngrok not found — install it (https://ngrok.com/download) and run `mars pair` again"))?;

    // ngrok logs `... url=https://<name>.ngrok-free.dev ...` to stdout when the tunnel comes up;
    // scan for it in a drain thread (so a full pipe never blocks ngrok) and hand it back.
    let stdout = child.stdout.take().ok_or_else(|| fail("no tunnel output"))?;
    let (tx, rx) = mpsc::channel::<std::result::Result<String, SpawnFail>>();
    // A pinned custom domain need not contain "ngrok" (paid custom domains don't), so accept any
    // URL that matches the configured host as well.
    let expect_host = domain.map(bare_host);
    // KEEP ngrok's own account of itself. This thread already reads every line and threw all but
    // the URL away — so the one component that knows why a tunnel died wrote its explanation into
    // a pipe nobody read. A tunnel went down today, its local API kept reporting a healthy
    // tunnel, and the outage was misdiagnosed twice as a phone problem because there was no record
    // anywhere. Appended, capped, and never fatal: a log that breaks the tunnel is worse than none.
    let log = crate::sys::paths::home_dir().map(|h| h.join(".mars").join("tunnel.log"));
    if let Some(p) = &log {
        // Start each run clean rather than growing without bound — the interesting window is
        // always "since this tunnel came up".
        if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); }
        let _ = std::fs::write(p, format!("--- tunnel started {} ---\n", crate::worklog::now_secs()));
    }
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        let mut sent = false;
        let mut sink = log.and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
        for line in reader.lines().map_while(|l| l.ok()) {
            if let Some(f) = sink.as_mut() {
                let _ = writeln!(f, "{line}");
            }
            if sent {
                continue;
            }
            if let Some(idx) = line.find("url=https://") {
                let url: String = line[idx + 4..].chars().take_while(|c| !c.is_whitespace()).collect();
                let ok = url.contains("ngrok") || expect_host.as_ref().is_some_and(|h| url.contains(h.as_str()));
                if ok {
                    let _ = tx.send(Ok(url.trim_end_matches('/').to_string()));
                    sent = true;
                }
            } else if let Some(f) = ngrok_error_in(&line) {
                let _ = tx.send(Err(f));
                sent = true;
            }
        }
    });

    match rx.recv_timeout(Duration::from_secs(25)) {
        Ok(Ok(url)) => Ok((child, url)),
        Ok(Err(f)) => {
            let _ = child.kill();
            Err(f)
        }
        Err(_) => {
            let _ = child.kill();
            Err(fail(
                "timed out waiting for an ngrok tunnel URL — is the authtoken set? (`ngrok config \
                 add-authtoken …`) An orphaned `ngrok` from a dead bridge can also hold the tunnel \
                 while answering on no API port — `pgrep ngrok` and kill it, then retry.",
            ))
        }
    }
}

// ONE ADDRESS, UP TO THREE MACHINES.
//
// A free ngrok account has one address. Every machine on that account used to claim it; the first
// got it, and the rest printed pairing links that led to the first machine's bridge, which refused
// their token. The link looked right and the phone called the machine dead.
//
// Now each machine holds exactly ONE endpoint, and which one says what it is:
//
//   · the address itself, with a rule on it: a request for `/m/<machine>/…` that is not for the
//     holder is passed to that machine's private endpoint; everything else is the holder's own.
//   · a private endpoint named after the machine, which nothing but that rule can reach.
//
// A link always names its machine (`…/m/<machine>/ws`), so it goes on working whichever of the two
// its machine holds today. The bridge takes a connection on any path, so nothing else has to move.
//
// THREE is ngrok's number, not ours. A free account (and the first paid plan) may have three
// endpoints online and a private one counts: measured against a free account, the fourth was
// refused with ERR_NGROK_18021. One endpoint a machine is what makes three machines fit.
//
// The holder is whoever got there first. When it goes the address goes with it, so every machine
// keeps itself at one endpoint and prefers the address (`keep_shared`): a machine behind takes the
// address over when it is free, and drops its private endpoint the moment it has.

/// The header that says WHICH bridge answered. `BRIDGE_HEADER` proves a Mars bridge is there; on
/// an address several machines can stand behind, that is no longer the same as proving it is this
/// one.
const MACHINE_HEADER: &str = "X-Mars-Machine";

/// Pure: a machine id the rule can route to. The rule builds a hostname out of the request's
/// path, so the shape is pinned at both ends: nothing but `m` and hex ever becomes a target.
pub fn routable(machine: &str) -> bool {
    let hex = machine.strip_prefix('m').unwrap_or("");
    (6..=40).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Pure: the path that names a machine on a shared address.
pub fn machine_route(machine: &str) -> String {
    format!("/m/{machine}")
}

/// Pure: what a link is built on when the address is shared — `https://host/m/<machine>`.
pub fn shared_base(public: &str, machine: &str) -> String {
    format!("{}{}", public.trim_end_matches('/'), machine_route(machine))
}

/// Pure: the private endpoint a machine behind the address is reached through.
pub fn private_url(machine: &str) -> String {
    format!("https://mars-{machine}.internal")
}

/// Pure: the rule the holder of the address carries.
///
/// Two conditions, both needed. The first admits only a path that names a machine in Mars's own
/// shape, so a request can never be steered at some other private endpoint the account has
/// (`/m/db/` does not become `db.internal`). The second leaves the holder's own traffic alone: it
/// has no private endpoint to forward to, because its one endpoint is the address.
pub fn front_policy(machine: &str) -> serde_json::Value {
    serde_json::json!({
        "on_http_request": [{
            "expressions": [
                r#"req.url.path.matches("^/m/m[0-9a-f]{6,40}/")"#,
                format!(r#"!req.url.path.startsWith("/m/{machine}/")"#),
            ],
            "actions": [{
                "type": "forward-internal",
                "config": { "url": r#"https://mars-${req.url.path.split("/")[2]}.internal"# },
            }],
        }],
    })
}

/// Pure: the address ngrok says somebody else holds, out of its own ERR_NGROK_334 sentence
/// ("The endpoint 'https://name.ngrok-free.dev' is already online"). It is the only place a
/// machine that did not get the address can learn what the address is.
pub fn held_address(detail: &str) -> Option<String> {
    let host = detail.split_once("'https://")?.1.split('\'').next()?.trim_end_matches('/');
    (!host.is_empty() && !host.ends_with(".internal")).then(|| format!("https://{host}"))
}

fn write_front_policy(machine: &str) -> Option<std::path::PathBuf> {
    let path = crate::sys::paths::home_dir()?.join(".mars").join("tunnel-policy.json");
    std::fs::create_dir_all(path.parent()?).ok()?;
    std::fs::write(&path, front_policy(machine).to_string()).ok()?;
    Some(path)
}

/// Start Mars's own agent on an address that may be shared: holding it if nobody does, behind it
/// if somebody does. Returns the base a link is built on.
fn spawn_shared(local_port: u16, domain: Option<&str>, config: Option<&str>) -> std::result::Result<(std::process::Child, String), SpawnFail> {
    let me = crate::session::machine_id();
    let Some(policy) = routable(&me).then(|| write_front_policy(&me)).flatten() else {
        return spawn_agent(local_port, domain, config, None);
    };
    match spawn_agent(local_port, domain, config, Some(&policy)) {
        Ok((child, url)) => Ok((child, shared_base(&url, &me))),
        Err(f) if f.code == Some(334) => {
            let named = domain.map(|d| format!("https://{}", bare_host(d)));
            let Some(public) = held_address(&f.detail).or(named) else { return Err(f) };
            crate::session::debug_log(&format!("[rover] {public} is held by another agent — going behind it as {}", private_url(&me)));
            let (child, _) = spawn_agent(local_port, Some(&private_url(&me)), config, None)?;
            Ok((child, shared_base(&public, &me)))
        }
        // An account that will not take the rule still gets the tunnel it always had. Not for a
        // rejected token or a full agent count: the same start would fail the same way.
        Err(f) if f.code.is_some_and(|c| !matches!(c, 105 | 107 | 108 | 4018)) => {
            crate::session::debug_log(&format!("[rover] ngrok would not start with the sharing rule ({}) — starting without it", f.explain()));
            spawn_agent(local_port, domain, config, None)
        }
        Err(f) => Err(f),
    }
}

/// The base this bridge last announced, from the note it leaves at every start.
///
/// The agent can say which endpoint this machine holds. It cannot say what the address is when
/// the machine is behind it, nor whether the rule is on when the machine holds it; the bridge
/// knew both when it printed its link, and every later reader is checked from outside anyway.
fn announced_base() -> Option<String> {
    let note = std::fs::read_to_string(crate::sys::paths::home_dir()?.join(".mars/serve.url")).ok()?;
    let b = note.trim().strip_suffix("/ws")?;
    Some(b.replacen("wss://", "https://", 1).replacen("ws://", "http://", 1))
}

/// Which of the two endpoints this machine holds on a shared address: `Some(true)` the address,
/// `Some(false)` a private endpoint behind it, `None` when the base is not a shared one.
fn holds_address(port: u16, base: &str) -> Option<bool> {
    let me = crate::session::machine_id();
    if !base.ends_with(&machine_route(&me)) {
        return None;
    }
    let private = private_url(&me);
    let behind = ngrok_api_candidates().iter().any(|api| {
        read_ngrok_agent(api).is_some_and(|ts| ts.iter().any(|t| t.public_url == private && tunnel_is_ours(t, port, None)))
    });
    Some(!behind)
}

/// Ask an agent for the address, with the rule on it. `Err` is ngrok's own reason.
fn claim_front(api: &str, port: u16, public: &str, machine: &str) -> std::result::Result<String, String> {
    post_endpoint(api, serde_json::json!({
        "name": "mars-front",
        "url": public,
        "upstream": { "url": format!("http://127.0.0.1:{port}") },
        "traffic_policy": front_policy(machine),
    }))
}

/// What an agent's `/api/endpoints` says about the endpoint at a public address.
#[derive(Debug, PartialEq)]
pub enum FrontRule {
    /// No endpoint there forwarding to this port: not this agent's to fix.
    Absent,
    /// It carries the rule that passes other machines' paths on.
    Present,
    /// It holds the address with no rule, under this name.
    Missing(String),
}

/// Pure: read an agent's endpoint list for the address this bridge holds.
pub fn front_rule(body: &str, public: &str, machine: &str, port: u16) -> FrontRule {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else { return FrontRule::Absent };
    let public = public.trim_end_matches('/');
    let mine = format!("/m/{machine}/");
    for e in v["endpoints"].as_array().into_iter().flatten() {
        let at = e["url"].as_str().map(|u| u.trim_end_matches('/'));
        let to = e["upstream"]["url"].as_str().unwrap_or_default();
        if at != Some(public) || !to.trim_end_matches('/').ends_with(&format!(":{port}")) {
            continue;
        }
        let rule = e["traffic_policy"].as_str().unwrap_or_default();
        if rule.contains("forward-internal") && rule.contains(&mine) {
            return FrontRule::Present;
        }
        return FrontRule::Missing(e["name"].as_str().unwrap_or_default().to_string());
    }
    FrontRule::Absent
}

/// The agent this bridge adopted holds the address — but with the rule on it?
///
/// Not if a Mars from before addresses were shared started it, and an in-place upgrade keeps that
/// agent running on purpose, so the phone never loses its tunnel. Adopted as it is, this machine
/// answers its own links and every machine behind it is unreachable, with nothing on either
/// machine saying why. So the endpoint is put back on the same agent, with the rule: a moment
/// without the address, during a restart that is already a blip for the phone.
fn adopt_front(port: u16, url: String) -> String {
    let me = crate::session::machine_id();
    if !routable(&me) || url.ends_with(".internal") {
        return url;
    }
    let public = url.strip_suffix(&machine_route(&me)).unwrap_or(&url).to_string();
    // Behind a shared address the adopted base is the holder's, not ours to change.
    if url != public && holds_address(port, &url) == Some(false) {
        return url;
    }
    for api in ngrok_api_candidates() {
        let Ok(resp) = ureq::get(&format!("{api}/api/endpoints")).timeout(Duration::from_secs(3)).call() else { continue };
        let Ok(body) = resp.into_string() else { continue };
        let name = match front_rule(&body, &public, &me, port) {
            FrontRule::Absent => continue,
            FrontRule::Present => return shared_base(&public, &me),
            FrontRule::Missing(name) => name,
        };
        let upstream = serde_json::json!({ "url": format!("http://127.0.0.1:{port}") });
        let _ = ureq::delete(&format!("{api}/api/endpoints/{name}")).timeout(Duration::from_secs(5)).call();
        return match claim_front(&api, port, &public, &me) {
            Ok(_) => {
                crate::session::debug_log(&format!("[rover] put the shared-address rule on the adopted endpoint {public}"));
                shared_base(&public, &me)
            }
            // Another machine took the address in that moment: stand behind it, as a fresh start would.
            Err(why) if why.contains("ERR_NGROK_334") => {
                match post_endpoint(&api, serde_json::json!({ "name": "mars-behind", "url": private_url(&me), "upstream": upstream })) {
                    Ok(_) => shared_base(&public, &me),
                    Err(e) => {
                        crate::session::debug_log(&format!("[rover] lost the address and could not go behind it: {e}"));
                        url
                    }
                }
            }
            // ngrok will not take the rule here: put the address back as it was.
            Err(why) => {
                crate::session::debug_log(&format!("[rover] the shared-address rule was refused ({why}); keeping the address without it"));
                let _ = post_endpoint(&api, serde_json::json!({ "name": "mars-front", "url": public, "upstream": upstream }));
                public
            }
        };
    }
    url
}

fn post_endpoint(api: &str, body: serde_json::Value) -> std::result::Result<String, String> {
    let resp = ureq::post(&format!("{api}/api/endpoints")).timeout(Duration::from_secs(20)).send_json(body);
    let text = match resp {
        Ok(r) => r.into_string().map_err(|e| e.to_string())?,
        Err(ureq::Error::Status(_, r)) => r.into_string().map_err(|e| e.to_string())?,
        Err(e) => return Err(e.to_string()),
    };
    parse_attach_response(&text)
}

/// Remove the endpoint an agent serves at `url`, by the name the agent gave it.
fn drop_endpoint(api: &str, url: &str) {
    let Ok(resp) = ureq::get(&format!("{api}/api/tunnels")).timeout(Duration::from_secs(3)).call() else { return };
    let Ok(v) = resp.into_json::<serde_json::Value>() else { return };
    for t in v["tunnels"].as_array().into_iter().flatten() {
        let at = t["public_url"].as_str().map(|u| u.trim_end_matches('/'));
        if let (true, Some(name)) = (at == Some(url), t["name"].as_str()) {
            let _ = ureq::delete(&format!("{api}/api/endpoints/{name}")).timeout(Duration::from_secs(5)).call();
        }
    }
}

/// Pure: what a machine on a shared address should do next, from the two things it can see.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum SharedStep {
    /// Holding the address and nothing else: as it should be.
    Rest,
    /// Holding both: a takeover that was cut short. Let the private one go.
    DropPrivate,
    /// Behind, or holding nothing: ask for the address.
    Claim,
}

pub fn shared_step(holds_front: bool, holds_private: bool) -> SharedStep {
    match (holds_front, holds_private) {
        (true, false) => SharedStep::Rest,
        (true, true) => SharedStep::DropPrivate,
        (false, _) => SharedStep::Claim,
    }
}

/// Keep this machine at one endpoint on a shared address, preferring the address itself.
///
/// The address belongs to whichever machine holds it, and that machine can be shut at any time —
/// taking every machine behind it off the air, since the rule that reaches them lives on the
/// endpoint that just went. So a machine behind asks for the address every `SHARED_RETAKE`. ngrok
/// answers ERR_NGROK_334 for as long as a holder is there, which makes the asking safe: it can
/// only succeed when there is nothing to take it from.
fn keep_shared(port: u16, base: String) {
    let me = crate::session::machine_id();
    let Some(public) = base.strip_suffix(&machine_route(&me)).map(str::to_string) else { return };
    let private = private_url(&me);
    let ours = {
        let private = private.clone();
        move |ts: &[NgrokTunnel], front: bool| {
            ts.iter().any(|t| tunnel_is_ours(t, port, None) && (t.public_url == private) != front)
        }
    };
    // The agent that carries this bridge, found once: after a lost endpoint it may list nothing
    // that points here, and it is still the agent to ask.
    let Some(api) = ngrok_api_candidates().into_iter().find(|api| read_ngrok_agent(api).is_some_and(|ts| ours(&ts, true) || ours(&ts, false))) else {
        return;
    };
    thread::spawn(move || loop {
        thread::sleep(SHARED_RETAKE);
        let Some(ts) = read_ngrok_agent(&api) else { continue };
        match shared_step(ours(&ts, true), ours(&ts, false)) {
            SharedStep::Rest => {}
            SharedStep::DropPrivate => drop_endpoint(&api, &private),
            SharedStep::Claim => match claim_front(&api, port, &public, &me) {
                Ok(_) => {
                    drop_endpoint(&api, &private);
                    println!("  this machine now holds the shared address — the one that held it has gone");
                    crate::session::debug_log(&format!("[rover] took over the shared address {public}"));
                }
                // Still held, and this machine has lost its own way in: go back behind.
                Err(why) if why.contains("ERR_NGROK_334") && !ours(&ts, false) => {
                    let again = post_endpoint(&api, serde_json::json!({
                        "name": "mars-behind",
                        "url": private,
                        "upstream": { "url": format!("http://127.0.0.1:{port}") },
                    }));
                    if let Err(why) = again {
                        crate::session::debug_log(&format!("[rover] could not go back behind the shared address: {why}"));
                    }
                }
                Err(why) if why.contains("ERR_NGROK_334") => {}
                Err(why) => crate::session::debug_log(&format!("[rover] could not take the shared address: {why}")),
            },
        }
    });
}

const SHARED_RETAKE: Duration = Duration::from_secs(20);

// REACHED THROUGH TAILSCALE.
//
// ngrok lends an account one address. Tailscale gives every machine a name of its own
// (`<machine>.<tailnet>.ts.net`) with its own certificate, so two machines never contend for one.
// Funnel is the part that makes that name answer from the public internet, which is what a phone
// that is not on the tailnet needs.
//
// Tailscale runs as the system's own service and remembers what it was told to publish, so there
// is no agent here to start, adopt or outlive: Mars asks for the machine's name, asks for the
// port to be published, and builds the same link on it.
//
// WRITTEN AGAINST TAILSCALE'S DOCUMENTED COMMAND AND JSON, NOT A LIVE TAILNET. The readers below
// are pure and checked against that documented shape; the first machine to run this for real is
// the test of the rest.

/// How this machine is reached, when somebody chose: `MARS_REACH` for one run, else the host
/// config that `mars pair --via` writes.
pub fn reach_choice() -> Option<String> {
    if let Some(r) = std::env::var("MARS_REACH").ok().map(|r| r.trim().to_string()).filter(|r| !r.is_empty()) {
        return Some(r);
    }
    let path = crate::sys::paths::home_dir()?.join(".mars").join("config.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v["reach"].as_str().map(str::trim).filter(|r| !r.is_empty()).map(String::from)
}

pub fn set_reach(via: &str) -> Result<()> {
    set_host_config("reach", serde_json::json!(via))
}

/// ngrok unless told otherwise — it is what every machine paired so far runs. A machine that has
/// Tailscale and no ngrok did not need to be asked.
pub fn reach_is_tailscale() -> bool {
    match reach_choice().as_deref() {
        Some("tailscale") => true,
        Some(_) => false,
        None => tool_version("ngrok", "version").is_none() && tailscale_bin().is_some(),
    }
}

/// The `tailscale` command. The Mac app does not put one on PATH by itself.
fn tailscale_bin() -> Option<String> {
    let app = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";
    ["tailscale", app].into_iter().find(|b| tool_version(b, "version").is_some()).map(String::from)
}

/// Pure: this machine's name on its tailnet, from `tailscale status --json` — or, in words, why
/// it has none yet.
pub fn tailscale_name(status: &str) -> std::result::Result<String, String> {
    let v: serde_json::Value = serde_json::from_str(status).map_err(|_| "Tailscale gave no status".to_string())?;
    match v["BackendState"].as_str().unwrap_or("") {
        "Running" => {}
        "NeedsLogin" | "NoState" => return Err("Tailscale is installed but this machine is not signed in".into()),
        "Stopped" => return Err("Tailscale is stopped on this machine".into()),
        other => return Err(format!("Tailscale is not ready ({other})")),
    }
    let name = v["Self"]["DNSName"].as_str().unwrap_or("").trim_end_matches('.');
    if name.is_empty() {
        return Err("this machine has no name on its tailnet — turn MagicDNS on in the Tailscale admin console".into());
    }
    Ok(name.to_string())
}

/// Pure: where Funnel publishes the bridge, from `tailscale funnel status --json`.
///
/// Read out of what Tailscale says it serves rather than assumed, because the public port is not
/// always 443: Funnel allows 443, 8443 and 10000, and a machine may already use the first.
pub fn funnel_base(status: &str, port: u16) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(status).ok()?;
    let to_bridge = |proxy: &str| {
        let p = proxy.trim_end_matches('/');
        p.ends_with(&format!("127.0.0.1:{port}")) || p.ends_with(&format!("localhost:{port}"))
    };
    v["AllowFunnel"].as_object()?.iter().filter(|(_, on)| on.as_bool() == Some(true)).find_map(|(hostport, _)| {
        let handlers = v["Web"][hostport]["Handlers"].as_object()?;
        handlers.values().any(|h| h["Proxy"].as_str().is_some_and(to_bridge))
            .then(|| format!("https://{}", hostport.strip_suffix(":443").unwrap_or(hostport)))
    })
}

/// Pure: a public port Funnel may use that this machine does not already serve something on.
/// Publishing on a port in use would replace what is there, and it is not Mars's to replace.
pub fn free_funnel_port(status: &str) -> Option<u16> {
    let v: serde_json::Value = serde_json::from_str(status).unwrap_or_default();
    let used = |p: u16| {
        v["TCP"].get(p.to_string()).is_some()
            || v["Web"].as_object().is_some_and(|w| w.keys().any(|k| k.ends_with(&format!(":{p}"))))
    };
    [443, 8443, 10000].into_iter().find(|p| !used(*p))
}

/// Run `tailscale …` and give it a limit. Turning Funnel on for the first time prints a link to
/// approve it and then waits for the approval; a bridge under a supervisor has nobody to click.
fn tailscale_run(bin: &str, args: &[&str], limit: Duration) -> std::result::Result<String, String> {
    let log = crate::sys::paths::home_dir().map(|h| h.join(".mars").join("tailscale.out")).ok_or("no home directory")?;
    let out = std::fs::File::create(&log).map_err(|e| e.to_string())?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut child = Command::new(bin).args(args).stdin(Stdio::null()).stdout(out).stderr(err).spawn().map_err(|e| e.to_string())?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if started.elapsed() < limit => thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                break None;
            }
        }
    };
    let said = std::fs::read_to_string(&log).unwrap_or_default().trim().to_string();
    match status {
        Some(s) if s.success() => Ok(said),
        _ => Err(said),
    }
}

/// Publish the bridge through Tailscale and return the base a link is built on.
pub fn tailscale_base(port: u16) -> Result<String> {
    let bin = tailscale_bin().ok_or_else(|| anyhow!(
        "Tailscale is not installed on this machine. Install it from https://tailscale.com/download, \
         sign in with `tailscale up`, then run `mars pair` again."
    ))?;
    let quick = Duration::from_secs(6);
    let status = tailscale_run(&bin, &["status", "--json"], quick).map_err(|why| anyhow!("Tailscale did not answer: {why}"))?;
    let name = tailscale_name(&status).map_err(|why| anyhow!("{why}. Run `tailscale up`, then `mars pair` again."))?;
    let serving = tailscale_run(&bin, &["funnel", "status", "--json"], quick).unwrap_or_default();
    if let Some(base) = funnel_base(&serving, port) {
        return Ok(base);
    }
    let public = free_funnel_port(&serving).ok_or_else(|| anyhow!(
        "Tailscale already publishes something on each port Funnel allows (443, 8443, 10000) on this \
         machine. Free one with `tailscale funnel status`, or reach this machine through ngrok: \
         `mars pair --via ngrok`."
    ))?;
    let https = format!("--https={public}");
    let target = port.to_string();
    if let Err(said) = tailscale_run(&bin, &["funnel", "--bg", &https, &target], Duration::from_secs(20)) {
        anyhow::bail!(
            "Tailscale would not publish the bridge. The first time, it needs HTTPS certificates and \
             Funnel approved for your tailnet; it prints the link to do that:\n\n{said}\n\n\
             Approve it, then run `mars pair` again. To do it by hand:  tailscale funnel --bg {https} {target}"
        );
    }
    let serving = tailscale_run(&bin, &["funnel", "status", "--json"], quick).unwrap_or_default();
    Ok(funnel_base(&serving, port).unwrap_or_else(|| match public {
        443 => format!("https://{name}"),
        p => format!("https://{name}:{p}"),
    }))
}

/// The base of a bridge Tailscale is already publishing, if it is.
fn tailscale_running_base(port: u16) -> Option<String> {
    let bin = tailscale_bin()?;
    let serving = tailscale_run(&bin, &["funnel", "status", "--json"], Duration::from_secs(6)).ok()?;
    funnel_base(&serving, port)
}

/// What `mars pair --check` says about Tailscale, with the next step for each line.
fn preflight_tailscale() -> Vec<Check> {
    let mut out = Vec::new();
    let Some(bin) = tailscale_bin() else {
        out.push(Check::fail("tailscale", "not installed", "https://tailscale.com/download, then `tailscale up`"));
        return out;
    };
    out.push(Check::ok("tailscale", tool_version(&bin, "version").unwrap_or_default()));
    let quick = Duration::from_secs(6);
    match tailscale_run(&bin, &["status", "--json"], quick).and_then(|s| tailscale_name(&s)) {
        Ok(name) => out.push(Check::ok("signed in", name)),
        Err(why) => {
            out.push(Check::fail("signed in", why, "tailscale up"));
            return out;
        }
    }
    let port = default_port();
    out.push(match tailscale_run(&bin, &["funnel", "status", "--json"], quick).ok().and_then(|s| funnel_base(&s, port)) {
        Some(base) => Check::ok("public address", base),
        None => Check::skip("public address", format!("not published yet — `mars pair` turns it on (tailscale funnel --bg {port})")),
    });
    out
}

// ROVER'S OWN NGROK ACCOUNT.
//
// The free plan has one domain and no random URLs. On a machine where that domain already fronts
// a service, the bridge has no hostname to live on — however many agents the plan allows, and
// whatever Mars does with the agent that is running. The fix is an account, and only a person can
// sign up for one. Everything after the sign-up is mechanical, so Mars does it: it takes the
// token once, writes a config of its own on its own API port (the machine's default config stays
// the other service's), starts the agent, learns the domain the account was given and pins it,
// and records the config so every later start — a new shell, a supervised relaunch — uses it.

/// The config Mars uses for its own agent: `MARS_NGROK_CONFIG` for one run, else what
/// `mars pair --own-ngrok` recorded, if that file is still there.
pub fn own_ngrok_config() -> Option<String> {
    if let Some(c) = std::env::var("MARS_NGROK_CONFIG").ok().filter(|c| !c.trim().is_empty()) {
        return Some(c);
    }
    let path = crate::sys::paths::home_dir()?.join(".mars").join("config.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v["ngrok_config"]
        .as_str()
        .filter(|p| std::path::Path::new(p).is_file())
        .map(String::from)
}

fn own_config_path() -> Option<PathBuf> {
    crate::config::state_path().map(|p| p.with_file_name("ngrok.yml"))
}

/// Pure: the config file for Rover's own agent.
pub fn own_ngrok_yaml(token: &str, api_port: u16) -> String {
    format!(
        "# Rover's own ngrok account, written by `mars pair --own-ngrok`. Not the machine's default\n\
         # ngrok config: that one belongs to whatever else runs ngrok here.\n\
         version: \"3\"\n\
         agent:\n  \
           authtoken: {token}\n  \
           web_addr: 127.0.0.1:{api_port}\n"
    )
}

/// Pure: plausible as an ngrok authtoken — long, and nothing YAML would need quoting.
pub fn looks_like_authtoken(t: &str) -> bool {
    t.len() >= 20 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Pure: the `authtoken:` value in an ngrok config, if any.
pub fn yaml_authtoken(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.trim().strip_prefix("authtoken:")?.trim().trim_matches(['"', '\'']).trim();
        (!v.is_empty()).then(|| v.to_string())
    })
}

/// Pure: the first agent API port, from the ones `mars pair` scans, that nothing holds.
pub fn pick_api_port(taken: impl Fn(u16) -> bool) -> Option<u16> {
    (4041..=4044).find(|p| !taken(*p))
}

/// The tokens of this machine's default ngrok config — compared, never shown. A person who
/// pastes the token they already have gets told at once instead of after a failed start.
fn default_ngrok_tokens() -> Vec<String> {
    let Some(h) = crate::sys::paths::home_dir() else { return vec![] };
    let mut paths = vec![
        h.join(".config/ngrok/ngrok.yml"),
        h.join("Library/Application Support/ngrok/ngrok.yml"),
        h.join(".ngrok2/ngrok.yml"),
    ];
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        paths.push(PathBuf::from(x).join("ngrok/ngrok.yml"));
    }
    paths.iter().filter_map(|p| std::fs::read_to_string(p).ok()).filter_map(|t| yaml_authtoken(&t)).collect()
}

/// Read a token without echoing it; piped stdin is read as one line, so `mars pair --own-ngrok <
/// token-file` works without the token reaching argv or shell history.
fn read_secret(prompt: &str) -> Result<String> {
    crate::setup::read_secret(prompt)
}

fn set_host_config(key: &str, value: serde_json::Value) -> Result<()> {
    let path = crate::sys::paths::home_dir()
        .ok_or_else(|| anyhow!("no home directory"))?
        .join(".mars")
        .join("config.json");
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut v: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    v[key] = value;
    std::fs::write(&path, serde_json::to_string_pretty(&v)?)?;
    Ok(())
}

/// Record the config Mars's own agent uses. Public for the selfcheck's round trip.
pub fn set_own_ngrok_config(path: &str) -> Result<()> {
    set_host_config("ngrok_config", serde_json::json!(path))
}

/// The whole setup, once: explain, take the token, write the config, start the agent, pin the
/// domain, remember. Returns the running agent so the bridge carries straight on.
fn own_ngrok_setup(local_port: u16, why: Option<&str>) -> Result<(std::process::Child, String)> {
    println!();
    match why {
        Some(why) => {
            println!("  \x1b[38;5;208mRover\x1b[0m needs a tunnel of its own, and this machine's ngrok account cannot give it one:");
            println!("  {why}.");
            println!();
            println!("  Give Rover its own free ngrok account — two minutes, once:");
        }
        None => println!("  Setting up an ngrok account of \x1b[38;5;208mRover\x1b[0m's own — it replaces any it had:"),
    }
    println!("    1. sign up with a different email   https://dashboard.ngrok.com/signup");
    println!("    2. copy that account's authtoken    https://dashboard.ngrok.com/get-started/your-authtoken");
    println!("    3. paste it below (it is not shown; Esc cancels)");
    println!();
    let path = own_config_path().ok_or_else(|| anyhow!("no config directory to keep Rover's ngrok config in"))?;
    let known = default_ngrok_tokens();
    for _ in 0..3 {
        let token = read_secret("  authtoken: ")?;
        if token.is_empty() {
            anyhow::bail!("no token given — nothing was changed. `mars pair --own-ngrok` asks again.");
        }
        if !looks_like_authtoken(&token) {
            println!("  ✗ that does not look like an ngrok authtoken — copy the whole value from the dashboard page");
            continue;
        }
        if known.contains(&token) {
            println!("  ✗ that is the token this machine's default ngrok config already uses — the account whose");
            println!("    domain is taken. Rover needs a different account.");
            continue;
        }
        let port = pick_api_port(|p| TcpListener::bind(("127.0.0.1", p)).is_err())
            .ok_or_else(|| anyhow!("ports 4041–4044 are all in use, so Rover's agent has nowhere to put its API"))?;
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        // A config that has not worked yet never replaces one that has: write beside it, and
        // move it into place only once ngrok has accepted the token. ngrok reads its config once,
        // at start, so the running agent does not notice the rename.
        let pending = path.with_extension("yml.pending");
        std::fs::write(&pending, own_ngrok_yaml(&token, port))?;
        crate::sys::fsperm::restrict_file(&pending)?;
        let cfg = path.to_string_lossy().to_string();
        println!("  starting Rover's agent …");
        match spawn_agent(local_port, None, Some(&pending.to_string_lossy()), None) {
            Ok((child, url)) => {
                std::fs::rename(&pending, &path)?;
                set_own_ngrok_config(&cfg)?;
                let host = host_of(&url).unwrap_or_else(|| url.clone());
                set_ngrok_domain(&host)?;
                println!("  \x1b[38;5;35m✓\x1b[0m Rover has its own ngrok account. Its domain, {host}, is pinned, so the");
                println!("    QR survives restarts. Config: {cfg} (API on 127.0.0.1:{port}).");
                println!();
                return Ok((child, url));
            }
            Err(f) => {
                let _ = std::fs::remove_file(&pending);
                println!("  ✗ {}", f.explain());
            }
        }
    }
    anyhow::bail!("three tries without a working account — nothing was recorded. `mars pair --own-ngrok` starts over.")
}

/// Classify each connection by peeking (no bytes consumed): a WebSocket upgrade goes to
/// the bridge; anything else gets the static app shell.
fn handle_conn(stream: TcpStream, socket: &std::path::Path) -> Result<()> {
    let mut peek = [0u8; 1024];
    let n = stream.peek(&mut peek).unwrap_or(0);
    let head = String::from_utf8_lossy(&peek[..n]).to_ascii_lowercase();
    if head.contains("sec-websocket-key") {
        bridge_ws(stream, socket)
    } else {
        serve_static(stream)
    }
}

/// Serve the built Rover bundle from this host.
///
/// **This used to return `index.html` for every path**, which loads a page whose every script and
/// stylesheet also arrives as that same HTML — so the app never started and the only visible
/// result was the bridge's own placeholder. A single-file "static server" is not a smaller static
/// server; it cannot serve an app at all.
///
/// Serving it here is the point of the LAN route: the hosted app is https and cannot dial
/// `ws://192.168.x.x`, so the copy that CAN talk to this bridge is the one this bridge hands out.
///
/// Unknown paths fall back to `index.html` because the router is client-side — `/desk` and
/// `/connect` are routes in the bundle, not files on disk.
fn serve_static(mut stream: TcpStream) -> Result<()> {
    let path = read_request_path(&stream).unwrap_or_else(|| "/".into());
    if let Some(dir) = std::env::var("MARS_WEB_DIR").ok().map(std::path::PathBuf::from) {
        // Take only the last segment chain and refuse `..`: this serves a directory to whoever
        // reaches the port, and a path that can climb out of it serves the whole disk.
        let rel = path.trim_start_matches('/').split('?').next().unwrap_or("");
        let safe = !rel.split('/').any(|seg| seg == ".." || seg == ".");
        let file = dir.join(rel);
        if safe && !rel.is_empty() && file.is_file() {
            if let Ok(bytes) = std::fs::read(&file) {
                let ctype = content_type(rel);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\n{BRIDGE_HEADER}: {}\r\n{MACHINE_HEADER}: {}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    env!("CARGO_PKG_VERSION"), crate::session::machine_id(), bytes.len(),
                );
                stream.write_all(head.as_bytes())?;
                stream.write_all(&bytes)?;
                stream.flush()?;
                return Ok(());
            }
        }
    }
    let body = std::env::var("MARS_WEB_DIR")
        .ok()
        .and_then(|dir| std::fs::read_to_string(std::path::Path::new(&dir).join("index.html")).ok())
        .unwrap_or_else(|| {
            "<!doctype html><meta charset=utf-8><title>Rover bridge</title>\
             <body style=\"font-family:monospace;background:#0a0a0a;color:#f5f2f0;padding:2rem\">\
             <h1 style=\"color:#ea5a3a\">Rover bridge</h1>\
             <p>The socket is live — this address serves no app.</p>\
             <p>Run <code>mars pair</code> on the host and open the link it prints.</p>\
             <p style=\"color:#8a8580\">Serving the app from here is a development path: it needs a \
             local build on <code>MARS_WEB_DIR</code>.</p></body>"
                .to_string()
        });
    // A header only this bridge sends. It is what makes a tunnel probe conclusive: ngrok's own
    // "tunnel not found" page is a perfectly good HTTP response, and without something of ours in
    // the answer, an edge that has lost its agent reads exactly like a working link.
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n{BRIDGE_HEADER}: {}\r\n{MACHINE_HEADER}: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        env!("CARGO_PKG_VERSION"),
        crate::session::machine_id(),
        body.len(),
        body
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()?;
    Ok(())
}

/// The path off the request line, without consuming the stream a websocket upgrade still needs.
fn read_request_path(stream: &TcpStream) -> Option<String> {
    let mut peek = [0u8; 2048];
    let n = stream.peek(&mut peek).ok()?;
    let head = String::from_utf8_lossy(&peek[..n]);
    let line = head.lines().next()?;
    let mut parts = line.split_whitespace();
    let _method = parts.next()?;
    Some(parts.next()?.to_string())
}

/// Enough of a MIME table to start an app. A `.js` served as `text/html` is refused by the module
/// loader, which is the same silent failure as serving no file at all.
fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "json" | "webmanifest" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "map" => "application/json; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Bridge one WebSocket to the daemon socket: daemon `Output` → WS `{t:"output"}`, and
/// inbound intents/keystrokes → the pane. Single-threaded WS loop; a dedicated thread
/// pumps the daemon's output through a channel so the loop never blocks on it.
fn bridge_ws(stream: TcpStream, socket: &std::path::Path) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(40))).ok();
    // A keystroke's echo is a few dozen bytes. With Nagle on, a small frame written while the
    // previous one is unacknowledged waits for that ACK, which the far side may delay by 40 ms.
    stream.set_nodelay(true).ok();
    let mut ws = accept(stream).map_err(|e| anyhow!("ws handshake failed: {e}"))?;

    // ── Phase 1: authenticate, and learn WHICH session this phone wants ─────────────────────
    //
    // One machine has one bridge (one port, one tunnel) but may run many sessions — and a QR for
    // a second session used to route to whichever session the bridge was bound to, so 'replyguy'
    // paired fine and then showed daemon-restart's board. The phone's hello now carries `s`, and
    // the daemon is dialed AFTER auth, per connection, for the session actually asked for. An
    // older phone sends no `s` and gets the bridge's own session, exactly as before.
    let valid = read_token();
    let mut wanted: Option<String> = None;
    let mut wanted_instance: Option<String> = None;
    // Whether this client said it can read binary mirror frames. See `BIN_MIRROR`.
    let mut client_bin = false;
    let auth_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if Instant::now() > auth_deadline {
            return Ok(()); // never presented a valid token → refuse
        }
        match ws.read() {
            Ok(Message::Text(txt)) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                    if v.get("t").and_then(|t| t.as_str()) == Some("hello") {
                        wanted = v.get("s").and_then(|s| s.as_str()).map(String::from).filter(|s| !s.is_empty());
                        wanted_instance =
                            v.get("i").and_then(|s| s.as_str()).map(String::from).filter(|s| !s.is_empty());
                        // OPT-IN, and base64 stays for a release. A client that predates binary
                        // frames says nothing here and keeps the old path; one that has been
                        // updated says so and gets bytes. Two-sided changes that assume the far
                        // side moved are how a working pairing becomes a blank screen.
                        client_bin = v
                            .get("bin")
                            .and_then(|b| b.as_bool())
                            .unwrap_or(false);
                    }
                }
                match auth_result(&txt, valid.as_deref()) {
                    AuthCheck::Ok => break,
                    AuthCheck::Bad => {
                        // A beat before refusing: the token is 128 bits so brute force is a
                        // fantasy, but a guessing loop gets nothing for free either.
                        thread::sleep(Duration::from_millis(250));
                        // SAY WHY. This closed silently, and the client's own comment says "the
                        // bridge refuses loudly … carry its own words rather than guessing from a
                        // close code" — but nothing here has ever sent that frame, so the client
                        // fell into its fallback and GUESSED "the pairing token may have been
                        // rotated" for every socket that opened and closed. That guess is right
                        // sometimes and unfalsifiable always, and it is the sentence a person then
                        // acts on.
                        //
                        // Measured before this line: a bad token closed at 257ms with zero frames
                        // and close code 1006 — indistinguishable from a wedged host.
                        let _ = ws.send(Message::Text(
                            serde_json::json!({
                                "t": "bye",
                                // WHO refused. A phone that asked for one machine and was
                                // answered by another can then say so, and try that machine's
                                // own path on the same address instead of calling it dead.
                                "machine": crate::session::machine_id(),
                                "message": "this link's token is not the one this bridge holds — \
                                            it was minted by a different bridge, or rotated since. \
                                            `mars pair` on the host prints a current link.",
                            })
                            .to_string()
                            .into(),
                        ));
                        let _ = ws.flush();
                        return Ok(());
                    }
                    AuthCheck::Other => {} // subscribe before auth → keep waiting
                }
            }
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(WsError::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return Ok(()),
        }
    }

    // ── Phase 2: resolve the daemon for the REQUESTED session, then bridge ──────────────────
    let socket_buf: std::path::PathBuf = match &wanted {
        Some(name) => {
            match session::resolve_wanted(name, wanted_instance.as_deref()) {
                Some((p, renamed)) => {
                    if let Some(now) = renamed {
                        let _ = ws.send(Message::Text(
                            serde_json::json!({ "t": "renamed", "from": name, "to": now })
                                .to_string()
                                .into(),
                        ));
                    }
                    p
                }
                None => {
                    // Refuse LOUDLY: an empty board wearing the right name is the failure mode
                    // that makes a misrouted bridge indistinguishable from a broken phone.
                    let _ = ws.send(Message::Text(format!(
                        "{{\"t\":\"bye\",\"message\":{}}}",
                        json_str(&format!("session '{name}' is not running on this machine"))
                    )));
                    return Ok(());
                }
            }
        }
        None => socket.to_path_buf(),
    };
    let socket: &std::path::Path = &socket_buf;

    // Dial the daemon as a READ-ONLY subscriber (non-takeover) — a phone glancing in
    // must not kick the person at the keyboard. The daemon pushes structured Board /
    // Briefing frames; it does not become the owning client.
    let daemon = crate::sys::control::connect(socket)?;
    let mut writer = daemon.try_clone()?;
    session::write_frame(&mut writer, &ClientFrame::Subscribe)?;

    // Daemon-reader thread → channel of already-JSON output frames for the WS.
    let (tx, rx) = mpsc::channel::<String>();
    // MIRROR FRAMES GO THEIR OWN WAY. A second channel rather than a sum type on the first,
    // because every one of the thirty-odd senders on `tx` is text and would otherwise have to say
    // so at each call site — thirty edits to express one fact about one frame.
    //
    // EVERYTHING the mirror says goes on it, text included. Its size and ack frames rode `tx`
    // while its bytes rode this, and the loop below drains `tx` first — so a `mirror.size` could
    // overtake the frames drawn at the old size, and an ack the frame before the one it answers.
    let (btx, brx) = mpsc::channel::<MirrorOut>();
    let mut mirror = MirrorLink::default();
    // This phone's live speech session, if it is holding talk: its id and the queue its thread
    // reads. One at a time, and gone with the connection.
    let mut live: LiveSpeech = None;
    // A clone for async results (the LLM proxy) pushed from the inbound handler.
    let action_tx = tx.clone();
    let reader_stream = daemon.try_clone()?;
    thread::spawn(move || {
        let mut lines = BufReader::new(reader_stream);
        let mut line = String::new();
        // Cooldown memory lives in `NOTIFY_SENT`, shared by the process — it was a map per
        // connection, which meant every reconnect re-armed every pane.
        //
        // Settings are read ONCE here rather than per board frame: boards arrive about once a
        // second, and a config file read at that rate answers a question that only changes when
        // somebody edits it. Reconnecting picks up an edit, which is the same granularity the
        // rest of the bridge already has.
        let tuning = crate::tuning::load();
        loop {
            line.clear();
            match lines.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if let Ok(frame) = serde_json::from_str::<ServerFrame>(line.trim()) {
                match frame {
                    // Structured board JSON is `{"session":…,"rows":[…],"ts":…}`; wrap it
                    // into the client's `{t:"snapshot",…}` event by splicing after the `{`.
                    ServerFrame::Board { json } => {
                        // EVERY BOARD IS A CHANCE TO INTERRUPT SOMEBODY, so the gates run here —
                        // the bridge sees every board, and it is the only process that both knows
                        // the rules and has a socket to the phone.
                        //
                        // The phone is a renderer. It never re-judges: a second copy of the rules
                        // on the client is two copies that will disagree, and the client is the
                        // one that cannot see a stall age or a foreground command.
                        // Checked like every other send in this loop. It was the one that
                        // discarded its result, so a dead channel swallowed the notification
                        // and the reader went on writing frames nobody would receive.
                        if let Some(n) = notify_for_board(&json, &tuning) {
                            if tx.send(n).is_err() {
                                break;
                            }
                        }
                        let wrapped = format!("{{\"t\":\"snapshot\",{}", &json[1..]);
                        if tx.send(wrapped).is_err() {
                            break;
                        }
                    }
                    ServerFrame::Briefing { json } => {
                        let wrapped = format!("{{\"t\":\"briefing\",\"briefing\":{json},\"ts\":0}}");
                        if tx.send(wrapped).is_err() {
                            break;
                        }
                    }
                    // Live pane screen (the phone watching a terminal). `{pane,text}` →
                    // `{t:"screen",pane,text}`.
                    ServerFrame::PaneScreen { json } => {
                        let wrapped = format!("{{\"t\":\"screen\",{}", &json[1..]);
                        if tx.send(wrapped).is_err() {
                            break;
                        }
                    }
                    // Raw ANSI (the peek rung) — present only on an attach, not a Subscribe.
                    ServerFrame::Output { b64 } => {
                        if tx
                            .send(format!("{{\"t\":\"output\",\"paneId\":\"main\",\"b64\":\"{b64}\"}}"))
                            .is_err()
                        {
                            break;
                        }
                    }
                    // Raw PTY bytes of a specifically watched pane (the xterm.js renderer):
                    // seed + deltas, tagged with the pane id so the phone routes them.
                    ServerFrame::PaneHistory { pane, b64, lines, total } => {
                        if tx
                            .send(format!(
                                "{{\"t\":\"history\",\"paneId\":\"{pane}\",\"b64\":\"{b64}\",\"lines\":{lines},\"total\":{total}}}"
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                    // A window of a pane's transcript, addressed by line id.
                    ServerFrame::PaneLines { pane, from, first, total, rows } => {
                        let rows: Vec<String> =
                            rows.iter().map(|r| format!("\"{r}\"")).collect();
                        if tx
                            .send(format!(
                                "{{\"t\":\"lines\",\"paneId\":\"{pane}\",\"from\":{from},\"first\":{first},\"total\":{total},\"rows\":[{}]}}",
                                rows.join(",")
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                    ServerFrame::PaneOutput { pane, b64 } => {
                        if tx
                            .send(format!("{{\"t\":\"output\",\"paneId\":\"{pane}\",\"b64\":\"{b64}\"}}"))
                            .is_err()
                        {
                            break;
                        }
                    }
                    ServerFrame::Exit { message } => {
                        let _ = tx.send(format!("{{\"t\":\"bye\",\"message\":{}}}", json_str(&message)));
                        break;
                    }
                    _ => {}
                }
            }
        }
    });

    // Auth already happened — phase 1 gated this connection before the daemon was even dialed.
    // What remains of enforcement here is ROTATION: a token reset (`mars serve --reset`) is
    // picked up within a second and drops the socket.
    let valid = read_token();
    let mut last_token_check = Instant::now();

    // A phone is genuinely here, aimed at this resolved session. Spend the ~4.3s agent ramp NOW,
    // while they are still reading the briefing, rather than after they have asked something and
    // are watching a halo breathe.
    if let Some(n) = socket.file_stem().map(|s| s.to_string_lossy().to_string()) {
        warm_rover(n);
    }

    // WAKE FOR WHAT IS WAITING TO GO OUT. The loop below blocks in `ws.read`, and only reaches
    // the queues when that times out — so a frame could sit for the whole read timeout plus the
    // sleep after it, 50 ms, before it was sent. Every keystroke's echo paid that. Authentication
    // is done; from here the read only has to be short enough that the queues never wait long.
    let poll = Duration::from_millis(crate::tuning::load().bridge_poll_ms.max(1));
    ws.get_ref().set_read_timeout(Some(poll)).ok();

    loop {
        // Reset: if the persisted token was rotated out from under us, drop this phone.
        if valid.is_some() && last_token_check.elapsed() >= Duration::from_secs(1) {
            last_token_check = Instant::now();
            if read_token() != valid {
                break;
            }
        }
        // Flush any daemon output waiting in the channel.
        while let Ok(msg) = rx.try_recv() {
            ws.send(Message::Text(msg))?;
        }
        // The mirror's frames, in the order it produced them. Consecutive repaints are joined
        // into one message: the bytes are the same, and a burst of output that drew three hundred
        // frames a second no longer costs three hundred messages through the tunnel.
        let mut bytes: Vec<u8> = Vec::new();
        while let Ok(m) = brx.try_recv() {
            match m {
                MirrorOut::Bytes(b) => {
                    if bytes.is_empty() {
                        bytes.push(BIN_MIRROR);
                    }
                    bytes.extend_from_slice(&b);
                }
                MirrorOut::Text(t) => {
                    if !bytes.is_empty() {
                        ws.send(Message::Binary(std::mem::take(&mut bytes)))?;
                    }
                    ws.send(Message::Text(t))?;
                }
            }
        }
        if !bytes.is_empty() {
            ws.send(Message::Binary(bytes))?;
        }
        // Read one inbound WS message (times out via the socket read timeout).
        match ws.read() {
            Ok(Message::Text(txt)) => {
                handle_client_msg(&mut writer, &action_tx, &btx, &mut mirror, &mut live, client_bin, socket, &txt);
            }
            Ok(Message::Binary(b)) => {
                handle_client_msg(&mut writer, &action_tx, &btx, &mut mirror, &mut live, client_bin, socket, &String::from_utf8_lossy(&b));
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            // The read timeout IS the wait; sleeping after it only delayed the queues further.
            Err(WsError::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

/// Model calls cost real quota and this socket faces a public tunnel URL — an authenticated
/// caller still gets a ceiling. One fixed window shared by every model-spending intent
/// (chat/ask/summarize): generous for two thumbs, ruinous for a loop. Refusals are said out
/// loud on the same channel the answer would have used, never silently dropped.
pub fn llm_spend_allowed() -> bool {
    // 20, not 12: Mission Control legitimately prefetches one summarize per workspace on board
    // load, so an 8-workspace board plus a few chat turns brushed the old ceiling in its first
    // minute — the limit exists to stop loops, not to tax opening the app.
    const MAX_PER_MIN: u32 = 20;
    static WINDOW: std::sync::Mutex<(u64, u32)> = std::sync::Mutex::new((0, 0));
    let now = crate::worklog::now_secs() / 60;
    let Ok(mut w) = WINDOW.lock() else { return false };
    if now != w.0 {
        *w = (now, 0);
    }
    if w.1 >= MAX_PER_MIN {
        return false;
    }
    w.1 += 1;
    true
}

enum AuthCheck { Ok, Bad, Other }
/// Classify a pre-auth inbound frame: the phone's `{t:"auth",token}` matching the valid token, an
/// auth carrying the WRONG token, or anything else (a hello/subscribe sent before the auth frame).
fn auth_result(txt: &str, valid: Option<&str>) -> AuthCheck {
    let v: serde_json::Value = match serde_json::from_str(txt) {
        Ok(v) => v,
        Err(_) => return AuthCheck::Other,
    };
    if v.get("t").and_then(|t| t.as_str()) != Some("auth") {
        return AuthCheck::Other;
    }
    match (valid, v.get("token").and_then(|t| t.as_str())) {
        (Some(a), Some(b)) if ct_eq(a.as_bytes(), b.as_bytes()) => AuthCheck::Ok,
        _ => AuthCheck::Bad,
    }
}

/// Constant-time equality for the pairing token. `==` on strings returns at the first differing
/// byte, and this check faces a PUBLIC tunnel URL — a remote caller who can time rejections can
/// grow a matching prefix byte by byte. Compare every byte regardless, fold the differences, and
/// let the length difference poison the result the same way.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

/// The LLM proxy: run the agent on the HOST, with the key that's already in this
/// process's environment (or reached via `mars keyd`). The phone sends only the question;
/// the key never leaves the machine. Mirrors `ask_cli` — blocking. Returns
/// `(answer, provenance, usable)`: `usable == false` means the host has no working key
/// (none set, or its limits/credits are expired) and the phone should use its fallback.
fn run_agent_ask(question: String) -> (String, String, bool) {
    run_agent_ask_with(question, false)
}

/// `deep` widens the budget for Rover's chat.
///
/// `AgentConfig::from_env` was built for the per-workspace MAP call — a one-line summary, so
/// `max_tokens: 512` and the cheapest model are exactly right there. Reusing it for a chat is why
/// answers came back snappy and useless: the model is asked to reason about a workspace and then
/// cut off mid-thought, with the fastest model available.
///
/// A chat is a different job. It is asked perhaps twice an hour, not once per pane per tick, so it
/// can afford room to think — and an answer worth reading is the entire point of the surface.
fn run_agent_ask_with(question: String, deep: bool) -> (String, String, bool) {
    let mut cfg = crate::agent::AgentConfig::from_env();
    if deep {
        cfg.max_tokens = 2048;
        // Only when nothing was pinned: an explicit LLM_MODEL is the engineer's choice and must
        // not be quietly overridden by a heuristic about what a chat deserves.
        // The MODEL is deliberately left alone.
        //
        // Upgrading it looked obvious and was wrong: on this machine `claude-sonnet-4-5` answers
        // "your credit balance is too low" while `claude-haiku-4-5` works, so silently reaching
        // for the better model would have turned a shallow chat into a broken one. A model the
        // engineer has not pinned is not ours to choose on their behalf — set MARS_LLM_MODEL to
        // change it, and know that it has to be a model your key can actually reach.
    }
    if !cfg.is_configured() {
        return ("No LLM key on the host.".to_string(), "none".to_string(), false);
    }
    let provenance = agent_provenance(&cfg);
    let (tx, rx) = mpsc::channel();
    crate::agent::ask(cfg, question, crate::palette::registry_context(), String::new(), Vec::new(), tx);
    loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(crate::agent::AgentEvent::Answer { text, .. }) => {
                let usable = !looks_like_key_failure(&text);
                return (text, provenance, usable);
            }
            Ok(_) => continue, // streaming/progress events — wait for the final answer
            Err(_) => return ("The agent didn't respond in time.".to_string(), provenance, false),
        }
    }
}

/// Heuristic: does this answer look like an auth / quota / rate-limit failure (so the phone
/// should fall back)? Provider errors come back as the Answer text; scoped to short,
/// error-shaped strings so a real answer that merely mentions "rate limit" isn't misread.
fn looks_like_key_failure(text: &str) -> bool {
    if text.len() > 240 {
        return false;
    }
    let t = text.to_ascii_lowercase();
    [
        "auth failed", "unauthorized", "invalid api key", "rate limit", "rate-limit", "quota",
        "insufficient", "credit", "exceeded", "billing", " 401", " 429", "payment required",
    ]
    .iter()
    .any(|p| t.contains(p))
}

/// A short "who answered" label for the phone: provider + the model's short name
/// (`groq · qwen/qwen3.8-27b`). The broker path hides the model it picks.
fn agent_provenance(cfg: &crate::agent::AgentConfig) -> String {
    if cfg.provider == "broker" {
        return "broker".to_string();
    }
    let model = cfg.model.rsplit('/').next().unwrap_or(cfg.model.as_str());
    if model.is_empty() { cfg.provider.to_string() } else { format!("{} · {model}", cfg.provider) }
}

/// Handle an inbound Rover message. `ask`/`summarize` are proxied to the host LLM (async,
/// result pushed back over `tx`); raw keystrokes/paste go to the pane.
/// What a mirror's reader thread hands the websocket loop, on one queue so the order survives.
enum MirrorOut {
    Bytes(Vec<u8>),
    Text(String),
}

/// One browser's mirror. PER CONNECTION: it was one per bridge process, so a second desk tab took
/// over the first one's keystrokes, and ending a replaced mirror there would have blanked the
/// other tab.
#[derive(Default)]
struct MirrorLink {
    /// The current mirror's write half, so a keystroke reaches the connection its frames come from.
    input: Option<crate::sys::control::Stream>,
    /// Which `mirror` request is current. Bumped on every one.
    ///
    /// A REPLACED MIRROR IS NOT A DEAD SESSION. Its reader thread used to announce `mirror.gone`,
    /// "the session ended", to a browser that had merely resized, so only the current one reports
    /// a death. It is also what stops a replaced mirror's frames at once: the thread checks it
    /// before forwarding each one.
    gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl MirrorLink {
    /// End the current mirror. Dropping our handle was not enough: the reader thread held the
    /// other half of the socket, so the daemon went on drawing that target and the bridge went on
    /// forwarding it — two frame streams at two sizes interleaved into one terminal, which is the
    /// band of `·` padding and half-old rows a resize left behind, and one more live render target
    /// in the daemon per resize.
    fn end(&mut self) {
        self.gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(old) = self.input.take() {
            let _ = old.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for MirrorLink {
    /// A closed tab ends its mirror now, not when the daemon next draws to a socket nobody reads.
    fn drop(&mut self) {
        self.end();
    }
}

type LiveSpeech = Option<(String, mpsc::Sender<crate::speech::LiveIn>)>;

fn handle_client_msg(
    writer: &mut impl Write,
    tx: &mpsc::Sender<String>,
    btx: &mpsc::Sender<MirrorOut>,
    mirror: &mut MirrorLink,
    live: &mut LiveSpeech,
    bin: bool,
    socket: &std::path::Path,
    txt: &str,
) {
    let v: serde_json::Value = match serde_json::from_str(txt) {
        Ok(v) => v,
        Err(_) => return,
    };
    // Judgements about what the manager said. Recorded before dispatch, and for `dismiss`/`snooze`
    // that is the WHOLE handling — they change nothing on the host by design. A dismissal is the
    // reader's opinion of a memo, not a request to delete it, and the agent owns that file.
    //
    // `seen` carries no side effect at all. It exists because an action log alone cannot tell a
    // memo that was ignored from one that was never on screen: both are silence. Only the pairing
    // of impressions with actions makes the log mean anything.
    if let Some(kind @ ("dismiss" | "snooze" | "seen" | "answer" | "ask" | "jump" | "summarize")) =
        v.get("t").and_then(|t| t.as_str())
    {
        crate::manager::record_client_event(kind, &v, crate::worklog::now_secs());
    }
    match v.get("t").and_then(|t| t.as_str()) {
        // Opinions, not commands — already recorded above, and there is nothing else to do.
        Some("dismiss") | Some("snooze") | Some("seen") | Some("jump") => {}
        // Reboot the session onto whatever `mars` is on disk now.
        //
        // Spawned DETACHED, as a separate short-lived process, and deliberately not done here.
        // The bridge is the phone's only route back to this machine: if it took part in the
        // restart it would be inside the blast radius, and a reboot that failed halfway would
        // leave no way to see that it had, let alone retry. It stays up, watches the daemon go
        // and come back, and re-resolves on the next connection like it already does for a
        // rename.
        // Upgrade the BRIDGE itself onto the binary on disk, by replacing its own process image.
        //
        // The tempting alternative is a supervisor: give this a launchd job so "restart" is just
        // "exit". Rejected, because it answers "who restarts the doorman" by adding a thing that
        // needs its own correctness — and the plist on this machine is the proof that decays. It
        // hardcodes `serve 0` for a session renamed days ago, and its KeepAlive is gated on a
        // flag file that does not exist, so supervision has been silently off the whole time.
        //
        // exec() has nothing above it to drift: same pid, same argv, new code, nothing external
        // involved. The listener closes across the exec and the new image rebinds within
        // milliseconds; ngrok holds the public tunnel throughout, so the phone sees the same brief
        // blip it already handles for a worker reboot.
        Some("reboot") if v.get("target").and_then(|x| x.as_str()) == Some("bridge") => {
            crate::manager::record_client_event("reboot-bridge", &v, crate::worklog::now_secs());
            match replace_self() {
                // Unreachable on success — exec does not return.
                Ok(()) => {}
                Err(e) => {
                    let _ = tx.send(format!(
                        "{{\"t\":\"toast\",\"text\":{}}}",
                        json_str(&format!("bridge upgrade refused: {e}"))
                    ));
                }
            }
        }
        Some("reboot") => {
            let session = v.get("session").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            crate::manager::record_client_event("reboot", &v, crate::worklog::now_secs());
            let _ = tx.send(format!(
                "{{\"t\":\"rebooting\",\"session\":{}}}", json_str(&session)
            ));
            if let Ok(exe) = std::env::current_exe() {
                let mut cmd = std::process::Command::new(exe);
                cmd.arg("reboot");
                if !session.is_empty() {
                    cmd.arg(&session);
                }
                cmd.stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                crate::sys::daemon::detach(&mut cmd);
                let _ = cmd.spawn();
            }
        }
        // Rover's chat. Routed through the same host-side proxy as `ask` for now, so the
        // surface is usable before the Claude Code agent behind it exists — see
        // design_ideas/rover_agent.md. Recorded either way: the questions people actually ask
        // ARE the requirements document for that agent, and they only exist if logged.
        Some("chat") => {
            let q = v.get("q").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if q.trim().is_empty() {
                return;
            }
            if !llm_spend_allowed() {
                let _ = tx.send(
                    "{\"t\":\"summary\",\"id\":\"chat\",\"summary\":{\"text\":\"Easy, captain — that's the model-call ceiling for this minute. Ask again shortly.\",\"computedBy\":\"rate-limit\"}}".to_string(),
                );
                return;
            }
            crate::manager::record_client_event("chat", &v, crate::worklog::now_secs());
            // Put the TARGET in front of the model. Without this the chat is an oracle that
            // cannot see the machine it is being asked about — "why did it fail?" is unanswerable
            // when nothing says what "it" is. The phone knows, because one thing is outlined on
            // screen, so it says so and this reads that thing's own note and recent output.
            let ctx = match (
                v.get("targetKind").and_then(|x| x.as_str()),
                v.get("targetId").and_then(|x| x.as_str()),
            ) {
                (Some(kind), Some(id)) => {
                    let c = crate::manager::target_context(kind, id);
                    if c.trim().is_empty() { String::new() } else {
                        format!("The captain is asking about this workspace. Everything here is \
                                 true of it right now:\n\n{c}")
                    }
                }
                _ => String::new(),
            };
            let sess = v.get("session").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let tx2 = tx.clone();
            let _ = tx2.send("{\"t\":\"summary\",\"id\":\"chat\",\"summary\":{\"text\":\"…\",\"streaming\":true}}".to_string());
            thread::spawn(move || {
                // A real Claude Code session on the subscription, not the summary-shaped LLM proxy:
                // it reads the repo, shares the manager's memory, and `--resume` keeps the
                // thread rather than starting fresh on every message.
                // Forward each delta as it lands. A turn costs ~4.3s before its first token and
                // up to 13s when it reads files; held back until complete that is a surface that
                // looks broken, and released as it arrives the same answer starts almost at once.
                let tx3 = tx2.clone();
                let tx4 = tx2.clone();
                let board = board_now(&sess);
                let projects = crate::timeline::projects(None);
                let ctx = format!("{}\n{ctx}", crate::aim::digest(&board, &projects, &docs_here(&projects)));
                let (answer, usable) = crate::manager::rover_chat_stream(
                    &sess, &q, &ctx, crate::worklog::now_secs(),
                    |so_far| {
                        // Cut the stream at the fence. The proposal block is machinery, and
                        // watching raw JSON type itself out below an answer reads as the thing
                        // having broken — the buttons arrive with the final frame instead.
                        let shown = match so_far.find("```do") {
                            Some(i) => so_far[..i].trim_end(),
                            None => so_far,
                        };
                        let _ = tx3.send(format!(
                            "{{\"t\":\"summary\",\"id\":\"chat\",\"summary\":{{\"text\":{},\"streaming\":true}}}}",
                            json_str(shown)
                        ));
                    },
                    |stage| {
                        // A separate id so a stage never overwrites the answer being typed.
                        let _ = tx4.send(format!(
                            "{{\"t\":\"summary\",\"id\":\"chat-stage\",\"summary\":{{\"text\":{},\"streaming\":true}}}}",
                            json_str(stage)
                        ));
                    },
                );
                let provenance = "claude code".to_string();
                let (prose, mut proposals) = crate::manager::split_proposals(&answer);
                // Ground `open` offers before they reach a thumb: resolve the path with the same
                // rules the eventual fs.read will use, and drop the offer if that fails. A card
                // for a file that will not open teaches the captain the button is decorative —
                // and the model DOES hallucinate paths, so the check has to live here, not in
                // the prompt.
                // Ground the offer AND canonicalise it. The phone reads the file back through
                // `fs.read`, which has no idea which session the path came from — so what it is
                // handed must already be absolute. Judging a path here and then shipping the
                // relative form would put a working button on a path that cannot be opened.
                let base = crate::manager::session_cwd(&sess);
                let board = board_now(&sess); // again: an agent may have gone while it was thinking
                proposals = proposals
                    .into_iter()
                    .filter_map(|p| crate::aim::ground(p, &board, &projects))
                    .filter_map(|mut p| {
                        if p.get("verb").and_then(|x| x.as_str()) != Some("open") {
                            return Some(p);
                        }
                        let raw = p.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        match resolve_path_in(base.as_deref(), &raw) {
                            Ok(rp) if rp.is_file() => {
                                p["path"] = serde_json::json!(rp.to_string_lossy());
                                Some(p)
                            }
                            _ => {
                                crate::session::debug_log(&format!(
                                    "[rover] dropped open offer for a path that will not read: {raw:?}"
                                ));
                                None
                            }
                        }
                    })
                    .collect();
                let summary = if usable {
                    format!(
                        "{{\"text\":{},\"computedBy\":{},\"proposals\":{}}}",
                        json_str(&prose),
                        json_str(&provenance),
                        serde_json::Value::Array(proposals)
                    )
                } else {
                    format!("{{\"text\":\"\",\"fallback\":true,\"staleReason\":{}}}", json_str(&answer))
                };
                let _ = tx2.send(format!("{{\"t\":\"summary\",\"id\":\"chat\",\"summary\":{}}}", summary));
            });
        }
        // A proposed next step was taken, or waved away. Neither changes anything on the host —
        // the point is the RECORD. An action nobody took and an action nobody was shown look
        // identical without it, and they are opposite facts about whether the suggestion was any
        // good.
        Some("act") | Some("act_dismiss") => {
            let kind = v.get("t").and_then(|x| x.as_str()).unwrap_or("act");
            crate::manager::record_client_event(kind, &v, crate::worklog::now_secs());
            // Taking an action still routes through the pane it belongs to; dismissing does not.
            if kind == "act" {
                if let (Some(pane), Some(keys)) = (
                    v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok()),
                    v.get("keys").and_then(|x| x.as_str()),
                ) {
                    let _ = session::write_frame(writer, &ClientFrame::PaneInput {
                        pane, data: keys.to_string(),
                    });
                }
            }
        }
        // One pane, explained once, by the session that holds its screen.
        Some("explain") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok());
            if let Some(pane) = pane.filter(|_| llm_spend_allowed()) {
                let _ = session::write_frame(writer, &ClientFrame::Explain { pane });
            }
        }
        // LLM proxy — the phone asks, the host answers with its own key.
        Some(kind @ ("ask" | "summarize")) => {
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("session").to_string();
            let q = if kind == "summarize" {
                format!("In one or two sentences, what is workspace '{id}' doing and what's the next step?")
            } else {
                v.get("q").and_then(|x| x.as_str()).unwrap_or("").to_string()
            };
            if q.trim().is_empty() {
                return;
            }
            if !llm_spend_allowed() {
                let _ = tx.send(format!(
                    "{{\"t\":\"summary\",\"id\":{},\"summary\":{{\"text\":\"rate limit — try again in a minute\",\"computedBy\":\"rate-limit\"}}}}",
                    json_str(&id)
                ));
                return;
            }
            let tx2 = tx.clone();
            // immediate "thinking" ping so the phone shows it's working
            let _ = tx2.send(format!(
                "{{\"t\":\"summary\",\"id\":{},\"summary\":{{\"text\":\"…\",\"streaming\":true}}}}",
                json_str(&id)
            ));
            thread::spawn(move || {
                let (answer, provenance, usable) = run_agent_ask(q);
                let summary = if usable {
                    format!("{{\"text\":{},\"computedBy\":{}}}", json_str(&answer), json_str(&provenance))
                } else {
                    // No usable key on the host — tell the phone to use its server fallback.
                    "{\"text\":\"\",\"fallback\":true}".to_string()
                };
                let _ = tx2.send(format!("{{\"t\":\"summary\",\"id\":{},\"summary\":{}}}", json_str(&id), summary));
            });
        }
        // Pane-targeted write-back — the phone answering a prompt (`y\n` / `n\n`).
        Some("answer") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok());
            let text = v.get("text").and_then(|x| x.as_str()).unwrap_or("");
            if let Some(pane) = pane {
                let _ = session::write_frame(writer, &ClientFrame::PaneInput { pane, data: text.to_string() });
            }
        }
        Some("key") | Some("paste") => {
            if let Some(data) = v.get("data").or_else(|| v.get("text")).and_then(|d| d.as_str()) {
                // Pane-targeted when the phone names a pane (typing into a specific
                // terminal, e.g. sending a command to Claude Code); else the focused pane.
                match v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok()) {
                    Some(pane) => {
                        let _ = session::write_frame(writer, &ClientFrame::PaneInput { pane, data: data.to_string() });
                    }
                    None => {
                        let _ = session::write_frame(writer, &ClientFrame::Paste(data.to_string()));
                    }
                }
            }
        }
        // Watch/stop-watching a pane's live screen (the phone reading a terminal).
        Some("watch") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok());
            let cols = v.get("cols").and_then(|x| x.as_u64()).map(|n| n as u16);
            let rows = v.get("rows").and_then(|x| x.as_u64()).map(|n| n as u16);
            // The xterm.js renderer asks for raw byte streaming; the DOM renderer omits it.
            let raw = v.get("raw").and_then(|x| x.as_bool()).unwrap_or(false);
            let _ = session::write_frame(writer, &ClientFrame::WatchPane { pane, cols, rows, raw });
        }
        Some("unwatch") => {
            let _ = session::write_frame(writer, &ClientFrame::WatchPane { pane: None, cols: None, rows: None, raw: false });
        }
        // The phone tells us how it greeted the captain, so the briefing can continue from it.
        Some("greeting") => {
            if let Some(text) = v.get("text").and_then(|x| x.as_str()) {
                let _ = session::write_frame(writer, &ClientFrame::RoverGreeting { text: text.to_string() });
            }
        }
        // Page upward in a watched pane: ask for `lines` of scrollback (xterm.js renderer).
        Some("history") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok());
            let lines = v.get("lines").and_then(|x| x.as_u64()).unwrap_or(200) as usize;
            if let Some(pane) = pane {
                let _ = session::write_frame(writer, &ClientFrame::PaneHistory { pane, lines });
            }
        }
        // A window of a watched pane's transcript, half-open [from, to) in line ids. A request
        // with an empty range is how a client asks "how much is there?" before it asks for any.
        Some("lines") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok());
            let from = v.get("from").and_then(|x| x.as_u64()).unwrap_or(0);
            let to = v.get("to").and_then(|x| x.as_u64()).unwrap_or(0);
            if let Some(pane) = pane {
                let _ = session::write_frame(writer, &ClientFrame::PaneLines { pane, from, to });
            }
        }
        // Open a new terminal tab in the session (additive; surfaces on the next board push).
        Some("new_terminal") => {
            let _ = session::write_frame(writer, &ClientFrame::NewTerminal);
        }
        // The same, with a coding agent started in it. The HOST decides when the shell is ready to
        // be written to — a bridge that sent `new_terminal` and then typed `claude` would be
        // guessing at that from the wrong side of the socket, and a launch line that lands before
        // the shell reads is swallowed in silence.
        Some("new_agent") => {
            let _ = session::write_frame(writer, &ClientFrame::NewAgent);
        }
        // Rename ONE workspace, addressed by the pane the phone is standing in. Unlike
        // `rename` (the session) this rides the subscribe writer: the daemon closes the stream
        // that sends `Rename`, but a workspace rename leaves the connection open, so the live
        // board keeps flowing and the new name arrives on the next push.
        Some("rename_workspace") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok());
            let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if let Some(pane) = pane {
                if !name.is_empty() {
                    let _ = session::write_frame(writer, &ClientFrame::RenameWorkspace { pane, to: name });
                }
            }
        }
        // Every live session on this host: the phone's fleet page renders the truth instead of
        // its own bookkeeping. Enumerate the socket dir and identify each — dead sockets are
        // filtered by the probe itself.
        Some("sessions.list") => {
            let mut out: Vec<serde_json::Value> = Vec::new();
            if let Ok(dir) = session::socket_dir() {
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.extension().and_then(|x| x.to_str()) != Some("sock") {
                            continue;
                        }
                        if let Some((name, _, attached)) = session::identify(&p) {
                            out.push(serde_json::json!({ "name": name, "attached": attached }));
                        }
                    }
                }
            }
            let _ = tx.send(serde_json::json!({ "t": "sessions.list", "sessions": out }).to_string());
        }
        // A whole new session: spawn its daemon here (the bridge is the same binary), and the
        // multiplexed routing serves it the moment its socket answers. The phone adds its own
        // fleet row — nothing else to do host-side.
        // A name to offer the person making a session. They can type another.
        Some("session.name") => {
            if let Ok(name) = session::next_auto_name() {
                let _ = tx.send(serde_json::json!({ "t": "session.name", "name": name }).to_string());
            }
        }
        Some("new_session") => {
            if let Some(name) = v.get("name").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                let msg = match session::spawn_daemon(name, None) {
                    Ok(()) => format!("session '{name}' is up"),
                    Err(e) => format!("could not start '{name}': {e}"),
                };
                let _ = tx.send(format!("{{\"t\":\"toast\",\"text\":{}}}", json_str(&msg)));
            }
        }
        // END the connection's own session — the phone's card carries the deliberate gesture,
        // and the aim is fixed by construction: only the session this socket serves can be
        // ended. The daemon flushes state on Kill (autosave before should_quit), same as
        // `mars kill`.
        Some("end_session") => {
            crate::manager::record_client_event("end_session", &v, crate::worklog::now_secs());
            let _ = session::write_frame(writer, &ClientFrame::Kill);
        }
        // Save a memo the agent OFFERED. Written by the bridge on the captain's press — the
        // agent itself still cannot touch the manager's files. Title-slugged alongside the
        // manager's own memos, so the feed, the archive and assignment all pick it up.
        Some("memo.note") => {
            let body = v.get("body").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let title = v.get("name").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("note").to_string();
            let session_name = socket.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            if !body.is_empty() && !session_name.is_empty() {
                let msg = match crate::manager::write_captain_note(&session_name, &title, &body) {
                    Ok(()) => "note saved to memos".to_string(),
                    Err(e) => format!("could not save the note: {e}"),
                };
                crate::manager::record_client_event("memo.note", &v, crate::worklog::now_secs());
                let _ = tx.send(format!("{{\"t\":\"toast\",\"text\":{}}}", json_str(&msg)));
            }
        }
        // Rename the session from the phone — reflected on the host. Carried on a FRESH
        // short-lived connection: the daemon closes the stream that sends Rename, so using
        // our subscribe writer would drop the live board. The daemon does the fs-rename and
        // the next board snapshot carries the new name back.
        Some("rename") => {
            if let Some(name) = v.get("name").and_then(|x| x.as_str()) {
                let name = name.trim();
                if !name.is_empty() {
                    // Re-resolve by instance rather than reusing the path captured when this
                    // websocket opened: after one rename that path is gone, so a SECOND rename
                    // from the phone would silently do nothing.
                    let live = remembered_instance()
                        .and_then(|id| session::socket_for_instance(&id))
                        .map(|(_, p)| p)
                        .unwrap_or_else(|| socket.to_path_buf());
                    if let Ok(mut conn) = crate::sys::control::connect(&live) {
                        let _ = session::write_frame(&mut conn, &ClientFrame::Rename { to: name.to_string() });
                    }
                }
            }
        }
        // Filesystem explorer — the phone browses/reads/edits host files directly. Reads
        // are self-contained here (this process already touches the fs for tokens/static
        // files); every path flows through `resolve_path`, the single seam where
        // allowed-roots containment will be re-woven later (none today, by decision).
        Some("fs.list") => {
            let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("");
            let _ = tx.send(fs_list_json(path));
        }
        // The manager view, computed from the tree on request. There is no index file to read,
        // so there is nothing to be stale. Three verbs rather than one because they change at
        // completely different rates — the board with every command you run, memos and health
        // only after an agent run — and the phone should not refetch a briefing to learn a
        // run tally.
        // Conversations the captain could bind to a pane, when Mars could not work it out.
        //
        // Discovery by pid fails often — a live `claude` pane with no `sessions/<pid>.json` and no
        // roster entry is the normal case, not the edge — and the honest answer to "we cannot tell
        // which conversation this is" is to ask, not to hide the feature. Titles come from Claude
        // Code's own `aiTitle`, so this is a list of names rather than a list of uuids.
        Some("agent.candidates") => {
            let cwd = v.get("cwd").and_then(|x| x.as_str()).filter(|c| !c.is_empty());
            let limit = v.get("limit").and_then(|x| x.as_u64()).unwrap_or(12).min(40) as usize;
            let (list, scoped) = crate::timeline::candidates(cwd, limit);
            let _ = tx.send(
                serde_json::json!({
                    "t": "agent.candidates",
                    "paneId": v.get("paneId").and_then(|x| x.as_str()).unwrap_or_default(),
                    "candidates": list,
                    // Whether these are THIS workspace's conversations or every one on the machine.
                    // The list looks identical either way, and binding a stranger's conversation to
                    // a pane is the failure the picker exists to prevent.
                    "scoped": scoped,
                })
                .to_string(),
            );
        }
        // The same question for one terminal: every conversation, likeliest first. Off the socket's
        // thread, because matching the screen reads the end of each recent transcript.
        Some("agent.find") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let cwd = v.get("cwd").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let open: Vec<String> = v.get("open").and_then(|x| x.as_array()).into_iter().flatten()
                .filter_map(|c| c.as_str().map(str::to_string))
                .collect();
            let session_name = socket.file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let list = crate::timeline::ranked(&crate::timeline::Clues {
                    cwd: &cwd,
                    screen: &crate::manager::pane_tail_now(&session_name, &pane, 60),
                    open: &open,
                    running: session::running(),
                });
                let _ = tx.send(
                    serde_json::json!({ "t": "agent.candidates", "paneId": pane, "candidates": list, "scoped": true, "ranked": true })
                        .to_string(),
                );
            });
        }
        // A person picked one. Mars holds it only while Claude has it on a screen.
        Some("agent.bind") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok());
            let chat = v.get("chat").and_then(|x| x.as_str()).filter(|c| session::valid_chat_id(c));
            if let (Some(pane), Some(chat)) = (pane, chat) {
                if let Ok(mut conn) = crate::sys::control::connect(socket) {
                    let _ = session::write_frame(&mut conn, &ClientFrame::BindChat { pane, chat: chat.to_string() });
                }
            }
        }
        // Where work can be started from the phone. Off the socket's thread, as `agent.find` is.
        Some("work.projects") => {
            let one = v.get("path").and_then(|x| x.as_str()).map(str::to_string);
            let tx = tx.clone();
            std::thread::spawn(move || {
                let list = crate::timeline::projects(one.as_deref());
                let _ = tx.send(serde_json::json!({ "t": "work.projects", "path": one, "projects": list }).to_string());
            });
        }
        Some("docs.recent") => {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let docs = crate::aim::docs_json(&docs_here(&crate::timeline::projects(None)));
                let _ = tx.send(serde_json::json!({ "t": "docs.recent", "docs": docs }).to_string());
            });
        }
        // Start Claude on a task. Only a refusal is answered here: the board row that carries this
        // `id` is the proof it started, and it outlives a phone that lost its connection.
        Some("work.start") => {
            let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let (id, cwd, task) = (text("id"), text("cwd"), text("task"));
            let copy = v.get("copy").and_then(|x| x.as_bool()).unwrap_or(false);
            let dir = std::path::Path::new(&cwd);
            // The task is one argument to Claude, and Linux allows one 128 KB.
            const TASK_MAX: usize = 100_000;
            let why = if !session::valid_chat_id(&id) || task.trim().is_empty() {
                Some("There was no task to send.")
            } else if task.len() > TASK_MAX {
                Some("That is too long to send as one task.")
            } else if !dir.is_absolute() || !dir.is_dir() {
                Some("That folder is no longer on the machine.")
            } else if copy && !crate::timeline::in_git(dir) {
                Some("A separate copy needs a git project, and this folder is not one.")
            } else {
                let frame = ClientFrame::StartWork { id: id.clone(), cwd, task, copy };
                let sent = crate::sys::control::connect(socket)
                    .is_ok_and(|mut conn| session::write_frame(&mut conn, &frame).is_ok());
                (!sent).then_some("This session is not running any more.")
            };
            if let Some(why) = why {
                let _ = tx.send(serde_json::json!({ "t": "work.refused", "id": id, "why": why }).to_string());
            }
        }
        // The agent conversation as rows, for the phone's timeline lens.
        //
        // The CHAT ID COMES FROM THE CLIENT, and that is safe for exactly one reason: it flows
        // through `valid_chat_id`, which admits only `[A-Za-z0-9_-]{1,64}`. No separator, no dot,
        // so nothing here can be steered out of `~/.claude/projects` — the same seam that disarmed
        // the restore-manifest injection. Without that check this would be an arbitrary-file read
        // wearing a conversation id.
        //
        // The bridge relays board frames rather than holding them, so it cannot map a pane to its
        // conversation on its own; the phone already has that mapping from the board it is
        // rendering, and sending it back is cheaper than teaching the bridge to cache.
        Some("agent.timeline") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let chat = v.get("chat").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let limit = v.get("limit").and_then(|x| x.as_u64()).unwrap_or(60).min(300) as usize;
            // HOW FAR BACK, in bytes. `limit` caps rows and was never the thing that bound: on a
            // long transcript the byte tail runs out first and the row cap is unreachable. A
            // reader who pulls at the top is asking for a deeper window, not more rows.
            let depth = v
                .get("bytes")
                .and_then(|x| x.as_u64())
                .unwrap_or(crate::timeline::TAIL_BYTES)
                .clamp(crate::timeline::TAIL_BYTES, crate::timeline::MAX_DEPTH_BYTES);
            let reply = if !crate::session::valid_chat_id(&chat) {
                // Not an error to report loudly: a shell pane simply has no conversation, and the
                // client says so rather than rendering an empty list that looks like a hung fetch.
                serde_json::json!({
                    "t": "agent.timeline", "paneId": pane, "rows": [],
                    "reason": "this workspace is not running a coding agent",
                })
            } else {
                match crate::timeline::rows_for(&chat, limit, depth) {
                    Some(w) => {
                        // WHOSE conversation this is, read off the transcript's own location rather
                        // than off anything the caller believes. Sent every poll because it costs
                        // one directory read, and because the moment it disagrees with the pane the
                        // reader is looking at is the moment they need to be told.
                        let (dir, title) = crate::timeline::identity_of(&chat)
                            .unwrap_or_else(|| (String::new(), String::new()));
                        serde_json::json!({
                            "t": "agent.timeline", "paneId": pane, "chat": chat,
                            "dir": dir, "title": title,
                            // WHERE THIS WINDOW STARTS, so "you have reached the beginning" is
                            // something the host knows rather than something the client infers
                            // from a row count that never described the byte window anyway.
                            "from": w.from, "total": w.total,
                            "rows": crate::timeline::rows_json(&w.rows),
                        })
                    }
                    None => serde_json::json!({
                        "t": "agent.timeline", "paneId": pane, "chat": chat, "rows": [],
                        "reason": "no transcript found for this conversation yet",
                    }),
                }
            };
            let _ = tx.send(reply.to_string());
        }
        // WHAT WAS ASKED AND SAID, A TURN AT A TIME. `agent.timeline` is a window on the end of
        // the file, measured in bytes and re-read on every poll: the right shape for watching an
        // agent work and the wrong one for reading back, because tool output is nearly all of the
        // bytes and the window holds a turn or two. This is asked for in turns, answered once,
        // and says where to ask from next.
        Some("agent.history") => {
            let pane = v.get("paneId").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let chat = v.get("chat").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let before = v.get("before").and_then(|x| x.as_u64());
            let turns = v.get("turns").and_then(|x| x.as_u64()).unwrap_or(10).clamp(1, crate::timeline::HISTORY_TURNS_MAX as u64) as usize;
            if !crate::session::valid_chat_id(&chat) {
                let _ = tx.send(serde_json::json!({
                    "t": "agent.history", "paneId": pane, "chat": chat, "turns": [],
                    "reason": "this workspace is not running a coding agent",
                }).to_string());
            } else {
                // Off the socket's thread: the first read of a long conversation can mean a
                // hundred megabytes, and everything else this connection carries would wait.
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let folder = crate::timeline::folder_of(&chat);
                    let reply = match crate::timeline::history_for(&chat, before, turns) {
                        Some(Ok(h)) => serde_json::json!({
                            "t": "agent.history", "paneId": pane, "chat": chat,
                            "from": h.from, "before": h.before, "total": h.total,
                            "turns": h.turns.iter().map(|t| {
                                let mut j = crate::timeline::turn_json(t);
                                j["made"] = serde_json::json!(made(t, folder.as_deref()));
                                j
                            }).collect::<Vec<_>>(),
                        }),
                        Some(Err(e)) => serde_json::json!({
                            "t": "agent.history", "paneId": pane, "chat": chat, "turns": [],
                            "reason": format!("this conversation could not be read: {e}"),
                        }),
                        None => serde_json::json!({
                            "t": "agent.history", "paneId": pane, "chat": chat, "turns": [],
                            "reason": "no transcript found for this conversation yet",
                        }),
                    };
                    let _ = tx.send(reply.to_string());
                });
            }
        }
        Some("manager.board") | Some("manager.memos") | Some("manager.health") => {
            let want = v.get("t").and_then(|t| t.as_str()).unwrap_or_default().to_string();
            let session_name = socket.file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
            let _ = tx.send(manager_view_json(&want, &session_name));
        }
        // Alerts for a phone with Rover closed (see `push.rs`).
        Some("push.set") => {
            let id = v["id"].as_str().unwrap_or("").to_string();
            let error = match (crate::push::Phone::from_frame(&v), crate::push::store_path()) {
                (Some(p), Some(path)) => crate::push::add_at(&path, p).err().map(|e| e.to_string()),
                (None, _) => Some("this machine cannot send to that phone's push address".into()),
                (_, None) => Some("this machine has no home directory to keep it in".into()),
            };
            let _ = tx.send(crate::push::status_json(&id, error.as_deref(), false));
        }
        Some("push.clear") => {
            let id = v["id"].as_str().unwrap_or("");
            let error = crate::push::store_path().and_then(|p| crate::push::remove_at(&p, id).err()).map(|e| e.to_string());
            let _ = tx.send(crate::push::status_json(id, error.as_deref(), false));
        }
        Some("push.seen") => {
            crate::push::seen(v["id"].as_str().unwrap_or(""), v["on"].as_bool().unwrap_or(false), crate::worklog::now_secs());
        }
        Some("push.test") => {
            let id = v["id"].as_str().unwrap_or("").to_string();
            let tx2 = tx.clone();
            thread::spawn(move || {
                let phone = crate::push::store_path().and_then(|p| crate::push::load_from(&p).into_iter().find(|x| x.id == id));
                let result = match phone {
                    Some(p) => crate::push::deliver(&p, &crate::push::test_message(&p), crate::worklog::now_secs()).map_err(|(_, why)| why),
                    None => Err("alerts are not on for this phone".into()),
                };
                let _ = tx2.send(crate::push::status_json(&id, result.as_ref().err().map(String::as_str), result.is_ok()));
            });
        }
        // Rover's speech key (see `speech.rs`). The key arrives once, in `speech.set`, and no
        // reply carries it back — every answer is `speech_status`, built from what may be shown.
        Some("speech.status") => {
            let _ = tx.send(speech_status("connected", None));
        }
        Some("speech.clear") => {
            if let Some(p) = crate::speech::store_path() {
                crate::speech::clear_at(&p);
            }
            let _ = tx.send(speech_status("connected", None));
        }
        Some("speech.set") => {
            let Some(provider) = v.get("provider").and_then(|x| x.as_str()).and_then(crate::speech::Provider::parse) else {
                return;
            };
            // "Use the Groq key this machine already has": no key crosses the bridge at all.
            let machine = v.get("source").and_then(|x| x.as_str()) == Some("machine");
            let key = if machine {
                crate::integration::groq_key().filter(|_| provider == crate::speech::Provider::Groq)
            } else {
                v.get("key").and_then(|x| x.as_str()).map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
            };
            let account = v.get("account").and_then(|x| x.as_str()).map(|a| a.trim().to_string());
            let Some(key) = key else {
                let _ = tx.send(speech_status("error", Some("no key to check")));
                return;
            };
            let _ = tx.send(speech_status("checking", None));
            let tx2 = tx.clone();
            thread::spawn(move || {
                let msg = match crate::speech::check(provider, &key, account.as_deref()) {
                    Ok(note) => {
                        let saved = crate::speech::Saved {
                            provider: provider.as_str().into(),
                            key: (!machine).then_some(key),
                            account: account.filter(|_| provider == crate::speech::Provider::Cloudflare),
                            checked_ts: crate::worklog::now_secs(),
                            note,
                        };
                        match crate::speech::store_path().map(|p| crate::speech::save_to(&p, &saved)) {
                            Some(Ok(())) => speech_status("connected", None),
                            _ => speech_status("error", Some("the key checked out but could not be saved on this machine")),
                        }
                    }
                    Err(f) => speech_status("error", Some(&f.detail)),
                };
                let _ = tx2.send(msg);
            });
        }
        // "Test" on the phone: ask the linked provider now and say how long it took.
        Some("speech.test") => {
            let Some(saved) = crate::speech::store_path().and_then(|p| crate::speech::load_from(&p)) else {
                let _ = tx.send(speech_status("error", Some("no speech key is linked on this machine")));
                return;
            };
            let tx2 = tx.clone();
            thread::spawn(move || {
                let mut v = speech_status_value("connected", None);
                v["test"] = match crate::speech::test_linked(&saved, crate::integration::groq_key()) {
                    Ok((_, ms)) => serde_json::json!({ "ok": true, "ms": ms as u64 }),
                    Err(f) => serde_json::json!({ "ok": false, "error": f.detail }),
                };
                let _ = tx2.send(v.to_string());
            });
        }
        Some("speech.transcribe") => {
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let fail = |reason: &str, detail: &str| {
                serde_json::json!({ "t": "speech.text", "id": id, "reason": reason, "error": detail }).to_string()
            };
            let Some(saved) = crate::speech::store_path().and_then(|p| crate::speech::load_from(&p)) else {
                let _ = tx.send(fail("key", "no speech key on this machine"));
                return;
            };
            if !llm_spend_allowed() {
                let _ = tx.send(fail("limit", "this machine's per-minute ceiling"));
                return;
            }
            use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
            let audio = match v.get("audio").and_then(|x| x.as_str()).map(|a| B64.decode(a)) {
                // A minute of compressed speech is well under a megabyte; this is a ceiling, not a guess.
                Some(Ok(a)) if !a.is_empty() && a.len() <= 12 << 20 => a,
                _ => {
                    let _ = tx.send(fail("provider", "the clip did not arrive whole"));
                    return;
                }
            };
            let mime = v.get("mime").and_then(|x| x.as_str()).unwrap_or("audio/webm").to_string();
            let (terms, cwd) = speech_words(&v, socket);
            let tx2 = tx.clone();
            thread::spawn(move || {
                let local = cwd.map(|c| crate::speech::local_terms(&c)).unwrap_or_default();
                let hints = crate::speech::hints(&terms, &local);
                let msg = match crate::speech::transcribe(&saved, &audio, &mime, &hints) {
                    Ok(text) => serde_json::json!({ "t": "speech.text", "id": id, "text": text }).to_string(),
                    Err(f) => serde_json::json!({ "t": "speech.text", "id": id, "reason": f.reason, "error": f.detail }).to_string(),
                };
                let _ = tx2.send(msg);
            });
        }
        // Live speech (see `speech.rs`): the phone sends what it hears while talk is held, and the
        // words come back as Cloudflare settles them. The session's thread owns Cloudflare's
        // socket and sends every `speech.live` frame itself; this only starts it and feeds it.
        Some("speech.live.start") => {
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            // One at a time. Letting go of the old session's queue is how it learns it was replaced.
            *live = None;
            if !llm_spend_allowed() {
                let f = crate::speech::Failure::new("limit", "this machine's per-minute ceiling");
                let _ = tx.send(crate::speech::live_failed(&id, &f));
                return;
            }
            let (terms, cwd) = speech_words(&v, socket);
            let (to_session, queue) = mpsc::channel();
            *live = Some((id.clone(), to_session));
            let tx2 = tx.clone();
            thread::spawn(move || {
                let saved = crate::speech::store_path().and_then(|p| crate::speech::load_from(&p));
                let local = cwd.map(|c| crate::speech::local_terms(&c)).unwrap_or_default();
                crate::speech::live(saved.as_ref(), &id, &crate::speech::hints(&terms, &local), &queue, &tx2);
            });
        }
        Some(t @ ("speech.live.audio" | "speech.live.stop" | "speech.live.drop")) => {
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
            // A frame for a session that was replaced, or never started, has nowhere to go.
            let Some((_, to_session)) = live.as_ref().filter(|(current, _)| current == id) else {
                return;
            };
            let _ = to_session.send(match t {
                "speech.live.audio" => crate::speech::LiveIn::Audio(v.get("pcm").and_then(|x| x.as_str()).unwrap_or("").to_string()),
                "speech.live.stop" => crate::speech::LiveIn::Stop,
                _ => crate::speech::LiveIn::Drop,
            });
        }
        // The archive, read-only: what the manager said, kept, by day. The phone browses it —
        // old briefings, workspace notes and memos that have since been rewritten or pruned.
        Some("manager.archive") => {
            let day = v.get("day").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let session_name = socket.file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
            let _ = tx.send(manager_archive_json(&day, &session_name));
        }
        // The queue. A directory read, computed on demand — there is no index to go stale, and
        // "what is in flight" is answered by which files exist rather than by a stored status.
        Some("brief.list") => {
            let rows = brief_rows();
            let _ = tx.send(serde_json::json!({"t": "brief.board", "briefs": rows}).to_string());
        }
        // Hand a brief to a worker. The bridge forwards and does NOT judge — the pane's tool scope
        // is read from the argv of the process actually running, which only the daemon can see.
        Some("brief.assign") => {
            if let (Some(pane), Some(brief)) = (
                v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok()),
                v.get("brief").and_then(|x| x.as_str()),
            ) {
                crate::manager::record_client_event("act", &v, crate::worklog::now_secs());
                let _ = session::write_frame(writer, &ClientFrame::AssignBrief {
                    pane, brief: brief.to_string(),
                });
            }
        }
        // Start an agent in a pane WITH the worker tool scope. One composer, host-side: the phone
        // never builds a shell line for a host whose version it does not know, and the deny-list
        // has exactly one definition.
        Some("brief.worker") => {
            if let Some(pane) = v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok()) {
                let _ = session::write_frame(writer, &ClientFrame::PaneInput {
                    pane, data: crate::briefs::worker_start_command(),
                });
            }
        }
        // Acceptance, observed rather than reported. Runs the brief's own commands here, in the
        // directory the brief recorded, with no shell anywhere in the path.
        Some("brief.verify") => {
            let id = v.get("brief").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let tx2 = tx.clone();
            // Off the reader thread: a build is minutes, and the bridge must keep serving the
            // board while it runs — a phone that goes dead during a verify looks like a crash.
            std::thread::spawn(move || {
                let rows = crate::briefs::dir()
                    .filter(|_| crate::briefs::safe_id(&id))
                    .and_then(|root| crate::briefs::read(&root.join(&id)))
                    .map(|b| crate::briefs::verify(&b, std::time::Duration::from_secs(600)))
                    .unwrap_or_default();
                let out: Vec<serde_json::Value> = rows.iter()
                    .map(|r| serde_json::json!({"cmd": r.cmd, "exit": r.exit, "note": r.note}))
                    .collect();
                let _ = tx2.send(serde_json::json!({
                    "t": "brief.verified", "brief": id, "rows": out,
                }).to_string());
            });
        }
        // THE WEB TERMINAL. A second daemon connection, opened as a Mirror, whose rendered
        // frames are pumped to this browser.
        //
        // A separate connection on purpose: the first one is a `Subscribe` and a socket speaks one
        // role for its lifetime. And a mirror must be able to come and go — a closed browser tab
        // should cost its own connection and nothing else, least of all the board this phone is
        // watching over the other one.
        //
        // Nothing is transcoded. `FrameWriter` already emits `ServerFrame::Output { b64 }`, which
        // is the same frame a real client receives, so the bytes reaching xterm.js are the bytes
        // MARS drew.
        Some("mirror") => {
            let cols = v.get("cols").and_then(|x| x.as_u64()).unwrap_or(120).clamp(20, 400) as u16;
            let rows = v.get("rows").and_then(|x| x.as_u64()).unwrap_or(32).clamp(8, 200) as u16;
            // WHERE THIS MIRROR IS. Forwarded verbatim; the daemon decides what it means. An
            // absent field is a client older than it, not a phone.
            let surface = v.get("surface").and_then(|x| x.as_str()).map(|x| x.to_string());
            // The pane to show alone, as a number or a numeric string — boards name panes as
            // strings. Anything else is no pane at all: the whole screen, as before this field.
            let pane = v.get("pane").and_then(|x| {
                x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))
            }).map(|p| p as usize);
            // ONE MIRROR PER BROWSER, REPLACED RATHER THAN STACKED.
            //
            // A resize re-sends `mirror` at the new size, and the daemon's handshake is once per
            // connection — so without this, every window drag would leave another live render
            // target behind, each drawing a full frame at a size nobody is looking at.
            //
            // Ending the old stream closes it; the daemon prunes the dead target on its next
            // draw, which is the same path a closed tab takes.
            mirror.end();
            let gen = mirror.gen.load(std::sync::atomic::Ordering::SeqCst);
            let Ok(sock) = crate::sys::control::connect(socket) else {
                let _ = btx.send(MirrorOut::Text(serde_json::json!({
                    "t": "mirror.gone", "why": "could not reach the session",
                }).to_string()));
                return;
            };
            let mut w = match sock.try_clone() { Ok(w) => w, Err(_) => return };
            if session::write_frame(&mut w, &ClientFrame::Mirror { cols, rows, surface: surface.clone(), pane }).is_err() {
                return;
            }
            // Kept so `mirror.key` can write to the same connection the frames come from — a
            // keystroke on a different socket would reach a daemon that has no idea which mirror
            // it belongs to.
            if let Ok(w2) = sock.try_clone() {
                mirror.input = Some(w2);
            }
            let bout = btx.clone();
            let live = mirror.gen.clone();
            std::thread::spawn(move || {
                let mut lines = BufReader::new(sock);
                let mut line = String::new();
                loop {
                    line.clear();
                    match lines.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    if live.load(std::sync::atomic::Ordering::SeqCst) != gen {
                        break;
                    }
                    match serde_json::from_str(line.trim()) {
                        // Same envelope the pane path uses, under its own name so a desk shell and
                        // a pane view can be open at once without reading each other's bytes.
                        Ok(ServerFrame::Output { b64 }) => {
                            // The decode happens here either way — the daemon hands us base64. On
                            // the binary path it happens ONCE, in Rust, instead of once per frame
                            // in the browser as a character loop over a JSON string.
                            if bin {
                                match B64.decode(&b64) {
                                    // Tagged with `BIN_MIRROR` when it is sent, once per message.
                                    Ok(bytes) => {
                                        if bout.send(MirrorOut::Bytes(bytes)).is_err() {
                                            break;
                                        }
                                    }
                                    // Undecodable base64 from our own daemon is not a thing to
                                    // paper over, but it is also not worth dropping the mirror
                                    // for: fall back to the text path and let the client see it.
                                    Err(_) => {
                                        if bout.send(MirrorOut::Text(serde_json::json!({"t": "mirror.data", "b64": b64}).to_string())).is_err() {
                                            break;
                                        }
                                    }
                                }
                            } else if bout.send(MirrorOut::Text(serde_json::json!({"t": "mirror.data", "b64": b64}).to_string())).is_err() {
                                break;
                            }
                        }
                        // The keystroke the next frame answers — see `ServerFrame::MirrorAck`.
                        Ok(ServerFrame::MirrorAck { seq }) => {
                            if bout.send(MirrorOut::Text(serde_json::json!({"t": "mirror.ack", "seq": seq}).to_string())).is_err() {
                                break;
                            }
                        }
                        // The size the session is ACTUALLY drawn at, which is not necessarily the
                        // size this browser asked for — the person at the desk decides that, and a
                        // tab opening must not move it. Forwarded so the browser can fit the whole
                        // grid into its window instead of showing the top-left corner of it and
                        // looking, correctly but uselessly, like a rendering bug.
                        Ok(ServerFrame::GridSize { cols, rows, desk }) => {
                            if bout.send(MirrorOut::Text(serde_json::json!({"t": "mirror.size", "cols": cols, "rows": rows, "desk": desk}).to_string())).is_err() {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                // Only the CURRENT mirror gets to report a death. A superseded one is ending
                // because the browser asked for a different size, which is the opposite of news.
                if live.load(std::sync::atomic::Ordering::SeqCst) == gen {
                    let _ = bout.send(MirrorOut::Text(serde_json::json!({"t": "mirror.gone", "why": "the session ended"}).to_string()));
                }
            });
        }
        // Typing into the web terminal. Straight through: the daemon decodes the bytes, because
        // the mapping from a terminal's bytes to MARS's chords is MARS's business and a second
        // copy of it in the phone bundle is a second copy that drifts.
        Some("mirror.key") => {
            let data = v.get("data").and_then(|x| x.as_str()).unwrap_or("");
            if !data.is_empty() {
                if let Some(w) = mirror.input.as_mut() {
                    // Carried straight through. The bridge does not read it — it belongs to the
                    // two ends that can actually time anything.
                    let seq = v.get("seq").and_then(|x| x.as_u64());
                    let _ = session::write_frame(
                        w,
                        &ClientFrame::MirrorKeys { data: data.to_string(), seq },
                    );
                }
            }
        }
        // THE WHEEL, as a wheel. The browser terminal turns an unhandled wheel into arrow keys,
        // so the client had to suppress it entirely rather than move MARS's selection every time
        // somebody read the screen. This gives it somewhere real to go.
        Some("mirror.wheel") => {
            if let Some(w) = mirror.input.as_mut() {
                let up = v.get("up").and_then(|x| x.as_bool()).unwrap_or(false);
                let col = v.get("col").and_then(|x| x.as_u64()).unwrap_or(0).min(u16::MAX as u64) as u16;
                let row = v.get("row").and_then(|x| x.as_u64()).unwrap_or(0).min(u16::MAX as u64) as u16;
                let _ = session::write_frame(w, &ClientFrame::MirrorWheel { up, col, row });
            }
        }
        // Same, for the planner scope — the one role allowed to write a brief.
        Some("brief.planner") => {
            if let Some(pane) = v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok()) {
                let _ = session::write_frame(writer, &ClientFrame::PaneInput {
                    pane, data: crate::briefs::planner_start_command(),
                });
            }
        }
        // Kick off ideation: mint an empty brief and set the planner in this pane filling it in.
        // The title is the whole payload because it is the only thing the host cannot derive —
        // everything else about the brief (its id, its path, its sections) is minted daemon-side.
        // REFINEMENT IS ONE GESTURE: pick a different option. No free-text editing of a binding
        // document, no second composer, no re-drafting — an override is definitionally a decision
        // already made, so it lands in the section that is already binding and already parsed.
        Some("brief.decide") => {
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let did = v.get("decision").and_then(|x| x.as_str()).unwrap_or("");
            let key = v.get("option").and_then(|x| x.as_str()).unwrap_or("");
            let dir = crate::briefs::dir().map(|d| d.join(id));
            // `safe_id` because this id names a directory and arrives over the wire.
            let out = match dir {
                Some(d) if crate::briefs::safe_id(id) && !did.is_empty() && !key.is_empty() => {
                    match crate::briefs::override_decision(&d, did, key) {
                        Ok(stale) => serde_json::json!({
                            "t": "brief.decided", "id": id, "decision": did,
                            "option": key.to_uppercase(), "stale": stale,
                        }),
                        Err(e) => serde_json::json!({
                            "t": "brief.decided", "id": id, "decision": did, "error": e.to_string(),
                        }),
                    }
                }
                _ => serde_json::json!({
                    "t": "brief.decided", "id": id, "error": "bad brief id, decision or option",
                }),
            };
            crate::manager::record_client_event("act", &v, crate::worklog::now_secs());
            let _ = tx.send(out.to_string());
            // The board is the source of truth for what the card renders, so re-read it rather
            // than patching the row client-side — two copies of a decision is two things to keep
            // true.
            let rows = brief_rows();
            let _ = tx.send(serde_json::json!({"t": "brief.board", "briefs": rows}).to_string());
        }
        // THE DOCUMENT ITSELF. "Read it" expanded to show the brief's ID, which is the one fact
        // about a brief nobody needs — the design, the acceptance criteria and the out-of-scope
        // list all stayed in a file on a machine you are not sitting at. Approving something you
        // cannot read is the failure this whole surface exists to prevent.
        Some("brief.archive") => {
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let out = match crate::briefs::archive(id) {
                Ok(_) => serde_json::json!({"t": "brief.archived", "id": id}),
                Err(e) => serde_json::json!({"t": "brief.archived", "id": id, "error": e.to_string()}),
            };
            crate::manager::record_client_event("act", &v, crate::worklog::now_secs());
            let _ = tx.send(out.to_string());
            // The board is the source of truth for what the card renders, so re-read it rather
            // than dropping the row client-side.
            let _ = tx.send(serde_json::json!({"t": "brief.board", "briefs": brief_rows()}).to_string());
        }
        Some("brief.read") => {
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let out = match crate::briefs::dir().filter(|_| crate::briefs::safe_id(id)) {
                Some(d) => {
                    let read = |f: &str| std::fs::read_to_string(d.join(id).join(f)).ok();
                    match read("brief.md") {
                        Some(md) => serde_json::json!({
                            "t": "brief.doc", "id": id, "md": md,
                            // Sent alongside rather than fetched separately: they are read
                            // together or not at all, and a second round trip is a second way for
                            // half the story to arrive.
                            "report": read("completed.md"),
                            "review": read("review.md"),
                        }),
                        None => serde_json::json!({"t": "brief.doc", "id": id, "error": "no brief.md"}),
                    }
                }
                None => serde_json::json!({"t": "brief.doc", "id": id, "error": "bad brief id"}),
            };
            let _ = tx.send(out.to_string());
        }
        Some("brief.draft") => {
            if let (Some(pane), Some(title)) = (
                v.get("paneId").and_then(|x| x.as_str()).and_then(|s| s.parse::<usize>().ok()),
                v.get("title").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()),
            ) {
                crate::manager::record_client_event("act", &v, crate::worklog::now_secs());
                // WHAT THE ARGUMENT SETTLED, carried with the title. Optional: a draft pressed
                // from a board rather than out of a conversation still sends none, and the planner
                // derives everything as it always did.
                let decisions: Vec<session::PriorDecision> = v
                    .get("decisions")
                    .and_then(|d| serde_json::from_value(d.clone()).ok())
                    .unwrap_or_default();
                let _ = session::write_frame(writer, &ClientFrame::DraftBrief {
                    pane,
                    title: title.chars().take(160).collect(),
                    decisions,
                });
            }
        }
        Some("fs.read") => {
            let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("");
            let _ = tx.send(fs_read_json(path));
        }
        Some("fs.write") => {
            let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let content = v.get("content").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let base = v.get("baseMtime").and_then(|x| x.as_u64());
            let _ = tx.send(fs_write_json(&path, &content, base));
        }
        // Structured intents (run/jump…) land here once the daemon has a JSON action
        // sink; until then they're recorded, not silently dropped.
        Some(other) => crate::session::debug_log(&format!("[rover] intent not yet wired: {other}")),
        None => {}
    }
}

/// Replace this process with the `mars` on disk now. Returns only on refusal — a successful
/// `exec` never comes back.
///
/// The version probe is the entire safety story and must come first. Exec'ing a binary that
/// cannot start is the one failure here with no way back: the bridge is the phone's only route to
/// this machine, and there is nothing above it to notice and retry. So the last act before the
/// point of no return is to run the candidate and require it to work.
/// Does this binary actually run? The gate that stands between a live bridge and a dead one.
///
/// Separated from the exec so it can be tested: the exec cannot be, because a successful one
/// replaces the test process. This half carries all the judgement; the other half is one line.
pub fn candidate_ok(exe: &Path) -> bool {
    Command::new(exe)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(unix)]
fn replace_self() -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    if !candidate_ok(&exe) {
        return Err(anyhow!("{} --version failed — keeping the bridge that works", exe.display()));
    }
    // Same argv, so whatever session and flags this bridge was started with are preserved.
    let args: Vec<String> = std::env::args().skip(1).collect();
    crate::session::debug_log("[rover] replacing bridge image with the binary on disk");
    Err(anyhow!("exec failed: {}", Command::new(&exe).args(&args).exec()))
}

#[cfg(not(unix))]
fn replace_self() -> Result<()> {
    Err(anyhow!("in-place upgrade needs a unix exec; restart the bridge by hand"))
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

const MANAGER_STALE_SECS: u64 = 2700;

// ── Filesystem explorer (fs.list / fs.read / fs.write) ───────────────────────────────
// v1 has NO path containment — reads/writes hit arbitrary absolute paths, exactly as the
// desktop editor already does. `resolve_path` is the single seam where allowed-roots /
// symlink / traversal guards will be added later; callers won't change when it tightens.

/// A read is capped to this many lines so a huge file can't blow the WS frame / phone; the
/// payload carries `truncated:true` past it. A transport safety bound, not an editor knob.
const FS_READ_MAX_LINES: usize = 20_000;
/// The same bound for a picture, which goes whole or not at all.
const FS_PICTURE_MAX: u64 = 4 * 1024 * 1024;

fn fs_home() -> PathBuf {
    crate::sys::paths::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// Directories whose contents are credentials, never documents. Denied even inside the root,
/// because the point of the bridge is reading your work, and nothing here is your work.
const FS_DENY: [&str; 6] = [".ssh", ".aws", ".gnupg", ".config/gh", ".kube", ".docker"];

/// Is `p` inside `root`, and outside every denied directory?
fn contained(p: &Path, root: &Path) -> bool {
    if !p.starts_with(root) {
        return false;
    }
    let Ok(rel) = p.strip_prefix(root) else { return false };
    // Compare whole path COMPONENTS, never a string prefix: `.sshfoo` starts with `.ssh` as text
    // and is a perfectly ordinary directory.
    let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into()).collect();
    if parts.iter().any(|c| c == ".env" || c.starts_with(".env.")) {
        return false;
    }
    !FS_DENY.iter().any(|deny| {
        let d: Vec<&str> = deny.split('/').collect();
        parts.windows(d.len()).any(|w| w.iter().zip(&d).all(|(a, b)| a == b))
    })
}

/// The path seam: expand `~`, canonicalize (resolving `..`/symlinks against the real fs), then
/// **verify containment**. A not-yet-existing write target canonicalizes its parent and rejoins
/// the name.
///
/// Order is the whole security property. Canonicalize FIRST, check SECOND — a check on the raw
/// string is defeated by `../` and by a symlink inside the root pointing out of it, both of which
/// canonicalization resolves before we ever look. Reversing these two lines silently reopens the
/// hole while every test still passes.
///
/// Without this, one authenticated frame read `~/.ssh/id_rsa`, and one wrote `~/.zshrc` — which is
/// remote code execution on the next shell. The bridge is reachable from a public tunnel, so a
/// leaked pairing token meant total host compromise rather than "somebody can see my terminals".
/// For the selfcheck: end a mirror holding `input` (or drop it, when `dropped`), as a resize or a
/// closed tab does. Returns the generation afterwards.
pub fn end_mirror_for_test(input: crate::sys::control::Stream, dropped: bool) -> u64 {
    let mut link = MirrorLink::default();
    link.input = Some(input);
    if dropped {
        drop(link);
        return 0;
    }
    link.end();
    link.gen.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn resolve_path_for_test(raw: &str) -> std::io::Result<PathBuf> {
    resolve_path(raw)
}

/// Selfcheck seams for the session-relative resolution.
pub fn resolve_path_in_for_test(base: Option<&std::path::Path>, raw: &str) -> std::io::Result<PathBuf> {
    resolve_path_in(base, raw)
}
/// The manager's reply to `want`, for the selfcheck: every reply must carry the type it answers.
pub fn manager_view_for_test(want: &str, session: &str) -> String {
    manager_view_json(want, session)
}
/// What the bridge answers one frame from a phone, for the selfcheck: live speech is answered
/// from a thread this starts, and nothing else walks that path without Cloudflare at the far end.
pub fn client_reply_for_test(frame: &str) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    let (btx, _) = mpsc::channel();
    handle_client_msg(&mut std::io::sink(), &tx, &btx, &mut MirrorLink::default(), &mut None, false, Path::new("selfcheck"), frame);
    rx.recv_timeout(Duration::from_secs(5)).ok()
}
pub fn fs_home_for_test() -> PathBuf {
    fs_home()
}

fn board_now(session: &str) -> serde_json::Value {
    crate::manager::board_json(session).and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default()
}

/// Documents the phone can open: `fs.read` refuses anything outside the shared folder.
fn docs_here(projects: &[serde_json::Value]) -> Vec<crate::aim::Doc> {
    let open: Vec<_> = projects.iter().filter(|p| p["path"].as_str().is_some_and(|d| resolve_path(d).is_ok())).cloned().collect();
    crate::aim::docs(&open, 200)
}

fn resolve_path(raw: &str) -> std::io::Result<PathBuf> {
    resolve_path_in(None, raw)
}

/// Resolve a path the way the SESSION would, not the way the bridge would.
///
/// A relative path only means something against a directory, and the two processes have different
/// ones: the chat agent runs in the session's own directory, while this bridge runs wherever it
/// was started — measured on this machine, `~/Code` against `~/Mars-Mission/mars-terminal`. So a
/// perfectly good `docs/design.md` from the agent resolved to nothing here, and the offer to open
/// it was dropped silently by the grounding check. Every session whose directory differs from the
/// bridge's was affected, which is nearly all of them.
///
/// Containment is unchanged: whatever the base, the result must still canonicalize inside $HOME
/// and outside the deny-list. A base cannot widen what is reachable, only disambiguate it.
fn resolve_path_in(base: Option<&std::path::Path>, raw: &str) -> std::io::Result<PathBuf> {
    let raw = raw.trim();
    let p = if raw.is_empty() || raw == "~" {
        fs_home()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        fs_home().join(rest)
    } else {
        let p = PathBuf::from(raw);
        match base {
            Some(b) if p.is_relative() => b.join(p),
            _ => p,
        }
    };
    let resolved = match p.canonicalize() {
        Ok(c) => c,
        Err(e) => match (p.parent(), p.file_name()) {
            (Some(parent), Some(name)) => parent.canonicalize()?.join(name),
            _ => return Err(e),
        },
    };
    // The root is canonicalized too: on macOS `$HOME` is often reached through `/System/Volumes`,
    // so comparing a canonical path against a raw root rejects every legitimate file.
    let root = fs_home().canonicalize().unwrap_or_else(|_| fs_home());
    if !contained(&resolved, &root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "outside the shared root",
        ));
    }
    Ok(resolved)
}

/// What a turn made besides its edits: the files its words point at that are there, can be opened from
/// the phone and were written since it was asked, and the Claude pages it gave a link to.
pub fn made(t: &crate::timeline::Turn, folder: Option<&Path>) -> Vec<String> {
    let own = |m: String| {
        if m.starts_with("https://") {
            return Some(m);
        }
        if folder.is_none() && !m.starts_with(['/', '~']) {
            return None;
        }
        let path = resolve_path_in(folder, &m).ok()?;
        let md = std::fs::metadata(&path).ok()?;
        let path = path.display().to_string();
        (md.is_file() && mtime_secs(&md) >= t.at? && !t.edited.contains(&path)).then_some(path)
    };
    crate::timeline::mentions(&t.said).into_iter().filter_map(own).collect()
}

fn mtime_secs(md: &std::fs::Metadata) -> u64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn io_code(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::NotFound => "notfound",
        _ => "denied",
    }
}

fn fs_error_json(path: &str, code: &str, message: &str) -> String {
    serde_json::json!({ "t": "fs.error", "path": path, "code": code, "message": message }).to_string()
}

fn fs_list_json(raw: &str) -> String {
    let dir = match resolve_path(raw) {
        Ok(p) => p,
        Err(e) => return fs_error_json(raw, io_code(&e), &e.to_string()),
    };
    let rd = match std::fs::read_dir(&dir) {
        Ok(r) => r,
        Err(e) => return fs_error_json(&dir.display().to_string(), io_code(&e), &e.to_string()),
    };
    // (name, is_dir, size, mtime); dotfiles included — the whole point.
    let mut rows: Vec<(String, bool, u64, u64)> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let md = e.metadata().ok();
        let is_dir = md.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = md.as_ref().map(mtime_secs).unwrap_or(0);
        rows.push((name, is_dir, size, mtime));
    }
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    let entries: Vec<_> = rows
        .into_iter()
        .map(|(name, dir, size, mtime)| serde_json::json!({ "name": name, "dir": dir, "size": size, "mtime": mtime }))
        .collect();
    serde_json::json!({
        "t": "fs.dir",
        "path": dir.display().to_string(),
        "parent": dir.parent().map(|p| p.display().to_string()),
        "entries": entries,
    })
    .to_string()
}


/// Slice the computed view for one verb. Computing the whole thing and slicing is deliberate:
/// it is a couple of kilobytes over a couple of dozen small files, so three separate walks would
/// buy nothing but three code paths to keep in step.
/// Which session's daemon currently holds the manager lock — the "who is doing the thinking"
/// debug fact. The lock records an instance id; resolving it to a live session name is the same
/// identity walk the bridge does, and `null` fields mean the lock is stale or free.
fn agent_home_json() -> serde_json::Value {
    let lock = crate::sys::paths::home_dir()
        .and_then(|h| std::fs::read_to_string(h.join(".mars/manager/agent.lock")).ok())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let Some(lock) = lock else { return serde_json::Value::Null };
    let owner = lock["owner"].as_str().unwrap_or_default().to_string();
    let session = session::socket_for_instance(&owner).map(|(name, _)| name);
    serde_json::json!({ "owner": owner, "session": session, "at_ts": lock["ts"] })
}

/// The speech key's state as the phone may see it: provider, when checked, whether this machine
/// already has a Groq key — never the key.
fn speech_status(state: &str, error: Option<&str>) -> String {
    speech_status_value(state, error).to_string()
}

/// The workspace's words for a speech request: the manager's `terms:` for it, and the directory
/// whose cheap facts (`speech::local_terms`) the caller reads on its own thread.
fn speech_words(v: &serde_json::Value, socket: &Path) -> (Vec<String>, Option<PathBuf>) {
    // `wid` is a path component, so it is held to the alphabet `new_wid` mints.
    let wid = v.get("wid").and_then(|x| x.as_str()).filter(|w| {
        !w.is_empty() && w.len() <= 80 && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    });
    let session_name = socket.file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
    let terms = wid
        .and_then(|w| {
            let dir = crate::manager::existing_session_dir_pub(&session_name)?;
            std::fs::read_to_string(dir.join("workspaces").join(format!("{w}.md"))).ok()
        })
        .map(|doc| crate::manager::terms_of_doc(&doc))
        .unwrap_or_default();
    let cwd = v.get("cwd").and_then(|x| x.as_str()).map(PathBuf::from).filter(|p| p.is_dir());
    (terms, cwd)
}

fn speech_status_value(state: &str, error: Option<&str>) -> serde_json::Value {
    let saved = crate::speech::store_path().and_then(|p| crate::speech::load_from(&p));
    #[allow(unused_mut)]
    let mut v = crate::speech::status_json(saved.as_ref(), crate::integration::groq_key_from(), state, error);
    // Named, so the phone can say where the key went: "Saved on studio, not on this phone."
    #[cfg(feature = "ssh")]
    {
        v["machine"] = serde_json::json!(crate::sys::proc::hostname().map(|h| h.trim_end_matches(".local").to_string()));
    }
    v
}

fn manager_view_json(want: &str, session: &str) -> String {
    let Some(repo) = crate::manager::repo_dir() else {
        return serde_json::json!({ "t": want, "error": "no manager repo" }).to_string();
    };
    let ts = crate::worklog::now_secs();
    let mut v = crate::manager::view(&repo, ts, MANAGER_STALE_SECS);
    // CONTEXT ISOLATION. The manager is one agent over many sessions, and its view aggregates
    // them all — but this connection serves exactly ONE session, and showing it another's memos
    // or briefing is how boards started bleeding into each other once the bridge multiplexed.
    // Scope by the durable DIRECTORY id, not the name: renames left stale dirs whose names
    // collide, and a name match with a fallback is how the wrong briefing got picked.
    let dir_id = crate::manager::existing_session_dir_pub(session)
        .and_then(|d| d.file_name().map(|x| x.to_string_lossy().to_string()));
    // FAIL CLOSED. This skipped filtering entirely when the directory could not be resolved, so
    // the one case where isolation is uncertain was the case that showed everything. A session
    // whose dir is missing is exactly when you know least about what belongs to it.
    //
    // `dir`, not `want`: this once shadowed the requested type, so every reply went out as the
    // board and labelled with the directory, and the phone — which reads replies by their type —
    // dropped all three. The selfcheck now asks for each and checks what comes back.
    let dir = dir_id.as_deref().unwrap_or("\u{0}never-matches");
    if let Some(memos) = v["memos"].as_array_mut() {
        memos.retain(|c| c["dir"].as_str() == Some(dir));
    }
    if let Some(sessions) = v["sessions"].as_array_mut() {
        sessions.retain(|e| e["dir"].as_str() == Some(dir));
    }
    let body = match want {
        "manager.memos" => serde_json::json!({ "memos": v["memos"] }),
        "manager.health" => serde_json::json!({
            "agentEnabled": v["agentEnabled"], "agentRuns": v["agentRuns"],
            "autopilot": v["autopilot"], "autopilotPaused": v["autopilotPaused"],
            // WHICH CONVERSATION THE MANAGER IS HAVING, forwarded so a client can render it as a
            // workspace of its own. This projection names every field it passes on, so a field
            // added to the index and not added here arrives nowhere — which is what happened on
            // the first attempt, and is the same shape of bug as the duplicated brief-row builder.
            "agentChat": v["agentChat"], "agentChatAt": v["agentChatAt"],
            // Rover's own readiness. The mark is gated on this so the control appears when it can
            // be used — a button that does nothing for four seconds teaches people it is broken.
            // `ready` is kept alongside `state` so a phone running an older bundle — which knows
            // only the boolean — keeps working instead of losing the mark on a host upgrade.
            "rover": { "state": rover_status().0, "ready": rover_status().0 == "ready", "rampMs": rover_status().1, "detail": rover_status().2 },
            // WHERE the manager runs: the lock's owner is an instance id; resolve it to the
            // session currently holding it, so the sidebar can say which daemon does the work.
            "agentHome": agent_home_json(),
            "agentStaleSecs": v["agentStaleSecs"],
        }),
        _ => serde_json::json!({ "sessions": v["sessions"] }),
    };
    let mut out = body;
    out["t"] = serde_json::Value::String(want.to_string());
    out["generated_ts"] = serde_json::json!(ts);
    out.to_string()
}

/// How many archive entries one answer carries. A day is tens of lines; the cap only matters if
/// something floods the file, and then it is exactly what stops the flood reaching the phone.
const ARCHIVE_MAX_ENTRIES: usize = 200;

/// One archive day, newest entries first, plus the list of days that exist. The requested day is
/// matched against the ENUMERATED list, never joined into a path — a string from a phone must
/// not aim, same rule as everywhere else on this boundary. Unknown or empty → the newest day.
/// The archive, scoped like everything else.
///
/// It took a day and nothing else, so while the live memo list was correctly isolated by session
/// the panel that reads OLD memos showed every session on the machine — you could be in `nourish`
/// and reading `mars-dev`'s. The isolation was written once for the live view and the archive was
/// simply never given it.
fn manager_archive_json(day: &str, session: &str) -> String {
    let ts = crate::worklog::now_secs();
    let Some(repo) = crate::manager::repo_dir() else {
        return serde_json::json!({ "t": "manager.archive", "error": "no manager repo", "generated_ts": ts }).to_string();
    };
    let dir = repo.join("archive");
    let mut days: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                return None;
            }
            p.file_stem().map(|s| s.to_string_lossy().to_string())
        })
        .filter(|s| s.len() == 10 && s.chars().all(|c| c.is_ascii_digit() || c == '-'))
        .collect();
    days.sort();
    days.reverse();
    let pick = if days.iter().any(|d| d == day) {
        day.to_string()
    } else {
        days.first().cloned().unwrap_or_default()
    };
    // The durable directory id, exactly as the live view scopes by — names get renamed and reused,
    // directories do not.
    let dir_id = crate::manager::existing_session_dir_pub(session)
        .and_then(|d| d.file_name().map(|x| x.to_string_lossy().to_string()));
    let mut entries: Vec<serde_json::Value> = Vec::new();
    if !pick.is_empty() {
        for line in std::fs::read_to_string(dir.join(format!("{pick}.jsonl")))
            .unwrap_or_default()
            .lines()
            .rev()
        {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            // FILTER BEFORE THE CAP, not after. Taking the newest N and then filtering means a
            // busy neighbour session can fill the window and leave this one looking empty — the
            // limit would silently become "the last N entries on the machine" rather than "the
            // last N of yours".
            match (&dir_id, v["session_id"].as_str()) {
                // Fail CLOSED. If this session's directory cannot be resolved, showing every
                // session's history is the one outcome worse than showing none.
                (None, _) => continue,
                (Some(want), Some(sid)) if sid == want => {}
                _ => continue,
            }
            entries.push(v);
            if entries.len() >= ARCHIVE_MAX_ENTRIES {
                break;
            }
        }
    }
    serde_json::json!({
        "t": "manager.archive", "days": days, "day": pick, "entries": entries, "generated_ts": ts,
    })
    .to_string()
}

pub fn fs_read_json(raw: &str) -> String {
    let path = match resolve_path(raw) {
        Ok(p) => p,
        Err(e) => return fs_error_json(raw, io_code(&e), &e.to_string()),
    };
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let ext = path.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
    let (mtime, size) = std::fs::metadata(&path).map(|m| (mtime_secs(&m), m.len())).unwrap_or((0, 0));
    let failed = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::InvalidData => {
            fs_error_json(&path.display().to_string(), "unreadable", "Rover can show text and pictures, and this is neither")
        }
        _ => fs_error_json(&path.display().to_string(), io_code(&e), &e.to_string()),
    };
    let mime = match ext.to_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "",
    };
    if !mime.is_empty() {
        if size > FS_PICTURE_MAX {
            return fs_error_json(&path.display().to_string(), "toobig", "this picture is too large to send");
        }
        return match std::fs::read(&path) {
            Ok(bytes) => serde_json::json!({
                "t": "fs.file", "path": path.display().to_string(), "name": name, "lang": ext, "mtime": mtime,
                "lines": [], "image": format!("data:{mime};base64,{}", B64.encode(bytes)),
            })
            .to_string(),
            Err(e) => failed(e),
        };
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => return failed(e),
    };
    let truncated = text.lines().count() > FS_READ_MAX_LINES;
    let body = if truncated {
        text.lines().take(FS_READ_MAX_LINES).collect::<Vec<_>>().join("\n")
    } else {
        text
    };
    // The bridge is a separate process with no live App/palette, so highlight against the
    // default palette. Feature off → `highlight` returns None → plain lines.
    let palette = crate::themes::resolve(None);
    let lines = match crate::syntax::highlight(&body, &ext, &palette) {
        Some(hl) => fs_lines_highlighted(&hl),
        None => fs_lines_plain(&body),
    };
    serde_json::json!({
        "t": "fs.file",
        "path": path.display().to_string(),
        "name": name,
        "lang": ext,
        "mtime": mtime,
        "truncated": truncated,
        "lines": lines,
    })
    .to_string()
}

fn fs_lines_highlighted(hl: &[Vec<(ratatui::style::Style, String)>]) -> serde_json::Value {
    let lines: Vec<_> = hl
        .iter()
        .enumerate()
        .map(|(i, runs)| {
            let spans: Vec<_> = runs
                .iter()
                .map(|(style, text)| match style.fg {
                    Some(c) => {
                        let [r, g, b] = crate::themes::rgb_of(c);
                        serde_json::json!({ "t": text, "c": format!("#{r:02x}{g:02x}{b:02x}") })
                    }
                    None => serde_json::json!({ "t": text }),
                })
                .collect();
            serde_json::json!({ "n": i + 1, "spans": spans })
        })
        .collect();
    serde_json::Value::Array(lines)
}

fn fs_lines_plain(text: &str) -> serde_json::Value {
    let lines: Vec<_> = text
        .lines()
        .enumerate()
        .map(|(i, l)| serde_json::json!({ "n": i + 1, "spans": [{ "t": l }] }))
        .collect();
    serde_json::Value::Array(lines)
}

fn fs_write_json(raw: &str, content: &str, base_mtime: Option<u64>) -> String {
    // Reads are capped; writes were not — a hostile paired device could fill the disk through
    // this seam one frame at a time. 2MB is generous for anything a phone legitimately edits.
    const FS_WRITE_MAX_BYTES: usize = 2 * 1024 * 1024;
    if content.len() > FS_WRITE_MAX_BYTES {
        return fs_error_json(raw, "too-large", "write exceeds the 2MB cap for phone edits");
    }
    let path = match resolve_path(raw) {
        Ok(p) => p,
        Err(e) => return fs_error_json(raw, io_code(&e), &e.to_string()),
    };
    // Optimistic-concurrency guard: refuse if the file moved under us since the phone read it.
    if let (Some(base), Ok(md)) = (base_mtime, std::fs::metadata(&path)) {
        if mtime_secs(&md) != base {
            return fs_error_json(&path.display().to_string(), "conflict", "file changed on disk since it was opened");
        }
    }
    if let Err(e) = std::fs::write(&path, content) {
        return fs_error_json(&path.display().to_string(), io_code(&e), &e.to_string());
    }
    let mtime = std::fs::metadata(&path).map(|m| mtime_secs(&m)).unwrap_or(0);
    serde_json::json!({ "t": "fs.saved", "path": path.display().to_string(), "mtime": mtime }).to_string()
}

// ── Preflight ────────────────────────────────────────────────────────────────────────────
//
// Everything that has to be true before a QR is worth printing, checked cheaply and up front.
// The alternative — start work and interpret the wreckage — is what produced a 25-second timeout
// ending in "is your authtoken set?", which is a guess about a condition we can simply read.

/// One preflight line. `Skip` is a real outcome, not a soft failure: pairing without a static
/// domain works fine, it just costs a re-scan later, and saying so is different from an error.
#[derive(Clone, Debug, PartialEq)]
pub enum CheckState {
    Ok(String),
    Skip(String),
    Fail(String),
}

#[derive(Clone, Debug)]
pub struct Check {
    pub name: &'static str,
    pub state: CheckState,
    /// What the developer should do. Printed only when it would help.
    pub fix: Option<String>,
}

impl Check {
    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Check { name, state: CheckState::Ok(detail.into()), fix: None }
    }
    fn skip(name: &'static str, detail: impl Into<String>) -> Self {
        Check { name, state: CheckState::Skip(detail.into()), fix: None }
    }
    fn fail(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Check { name, state: CheckState::Fail(detail.into()), fix: Some(fix.into()) }
    }
    pub fn failed(&self) -> bool {
        matches!(self.state, CheckState::Fail(_))
    }
}

/// The ngrok static domain: config first, environment as an override.
///
/// It lived only in `MARS_NGROK_DOMAIN`, which is lost in a new shell and invisible to the launchd
/// agent — so the "this URL survives restarts" promise quietly broke under exactly the supervision
/// meant to keep it alive.
pub fn ngrok_domain() -> Option<String> {
    if let Some(d) = std::env::var("MARS_NGROK_DOMAIN").ok().filter(|d| !d.trim().is_empty()) {
        return Some(d.trim().to_string());
    }
    let path = crate::sys::paths::home_dir()?.join(".mars").join("config.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v["ngrok_domain"].as_str().map(str::trim).filter(|d| !d.is_empty()).map(String::from)
}

/// Persist the domain where a new shell and the launchd agent will both find it.
pub fn set_ngrok_domain(domain: &str) -> Result<()> {
    set_host_config("ngrok_domain", serde_json::json!(domain.trim()))
}

fn tool_version(bin: &str, arg: &str) -> Option<String> {
    let out = std::process::Command::new(bin).arg(arg).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    Some(s.split_whitespace().find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| s.trim())
        .to_string())
}

/// Can the phone reach this machine.
pub fn preflight_bridge(session: Option<&str>) -> Vec<Check> {
    let mut out = Vec::new();

    out.push(match session {
        Some(s) => Check::ok("session", s.to_string()),
        None => Check::fail("session", "none running", "start one with `mars`"),
    });

    if reach_is_tailscale() {
        out.extend(preflight_tailscale());
        return out;
    }
    match tool_version("ngrok", "version") {
        Some(v) => out.push(Check::ok("ngrok", v)),
        None => out.push(Check::fail("ngrok", "not installed", "brew install ngrok — or reach this machine through Tailscale: mars pair --via tailscale")),
    }

    // Read the condition instead of inferring it from a tunnel that never appears — and read it
    // for the config the bridge will actually start with.
    let own = own_ngrok_config();
    let mut check = std::process::Command::new("ngrok");
    check.args(["config", "check"]);
    if let Some(c) = &own {
        check.args(["--config", c]);
    }
    let token_ok = check.output().map(|o| o.status.success()).unwrap_or(false);
    out.push(match (token_ok, &own) {
        (true, Some(c)) => Check::ok("authtoken", format!("Rover's own account ({c})")),
        (true, None) => Check::ok("authtoken", "configured"),
        (false, Some(c)) => Check::fail("authtoken", format!("{c} does not check out"), "mars pair --own-ngrok"),
        (false, None) => Check::fail("authtoken", "not configured", "ngrok config add-authtoken <token>"),
    });

    out.push(match ngrok_domain() {
        Some(d) => Check::ok("stable URL", d),
        // Skip carries no fix, and this is the one skip a reader wants to act on — a changing URL
        // means re-scanning after every restart, which is the most common "Rover stopped working".
        None => Check::skip(
            "stable URL",
            "not set — the QR changes on every restart. Reserve a free domain at \
             dashboard.ngrok.com/domains, then: mars pair --domain <name>.ngrok-free.dev",
        ),
    });
    out
}

/// Can the manager actually run. Independent of the bridge: a dead agent must never stop someone
/// pairing their phone, it just means the briefing will not move.
pub fn preflight_manager(probe: bool) -> Vec<Check> {
    let mut out = Vec::new();

    let have = tool_version("claude", "--version");
    match &have {
        Some(v) => out.push(Check::ok("claude", v.clone())),
        None => out.push(Check::fail(
            "claude",
            "not installed",
            "install Claude Code, then re-run `mars pair`",
        )),
    }

    if have.is_some() && probe {
        out.push(claude_can_run());
    }

    let enabled = crate::manager::repo_dir().is_some_and(|r| crate::manager::agent_enabled(&r));
    out.push(if enabled {
        Check::ok("agent", "on")
    } else {
        Check::skip("agent", "off")
    });
    out
}

/// One tiny turn, with the same environment scrub the manager's `run.sh` uses.
///
/// Worth its single small call: ANTHROPIC_API_KEY silently takes precedence over a claude.ai
/// login, so a stale or empty key makes the manager fail with "credit balance is too low" while
/// the developer's subscription is perfectly fine. Scrubbing it is what run.sh already does —
/// this check confirms the result rather than leaving them to discover it from a briefing that
/// never changes.
fn claude_can_run() -> Check {
    let out = std::process::Command::new("env")
        .args(["-u", "ANTHROPIC_API_KEY", "-u", "ANTHROPIC_AUTH_TOKEN", "claude", "-p", "ok"])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let keyed = std::env::var("ANTHROPIC_API_KEY").is_ok();
            Check::ok(
                "can run",
                if keyed { "on your subscription (API key ignored)" } else { "on your subscription" },
            )
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let line = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no output").trim();
            Check::fail("can run", line.chars().take(90).collect::<String>(), "run `claude` once to sign in")
        }
        Err(e) => Check::fail("can run", e.to_string(), "run `claude` once to sign in"),
    }
}

/// Render a group. Failures carry their fix; a skip states its cost and moves on.
pub fn print_checks(group: &str, checks: &[Check]) {
    println!("  \x1b[38;5;244m{group}\x1b[0m");
    for c in checks {
        let (mark, colour, detail) = match &c.state {
            CheckState::Ok(d) => ("✓", 35, d),
            CheckState::Skip(d) => ("·", 244, d),
            CheckState::Fail(d) => ("✗", 208, d),
        };
        println!("  \x1b[38;5;{colour}m{mark}\x1b[0m {:<13} {detail}", c.name);
        if let (CheckState::Fail(_), Some(fix)) = (&c.state, &c.fix) {
            println!("      \x1b[38;5;244m{fix}\x1b[0m");
        }
    }
}


/// Exercise the public path before showing a QR.
///
/// The bridge used to announce itself ready when the local listener bound, which proves nothing
/// about the tunnel. A QR that cannot work is worse than an error, because it moves the failure
/// onto a device with no diagnostics.
pub fn verify_public(base: &str) -> Vec<Check> {
    let mut out = Vec::new();

    let reachable = std::process::Command::new("curl")
        .args(["-sS", "-o", "/dev/null", "-m", "12", "-w", "%{http_code}", base])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|c| c.starts_with('2') || c.starts_with('3'));
    out.push(match reachable {
        Some(code) => Check::ok("reachable", format!("public URL answered {code}")),
        None => Check::fail("reachable", "no answer over the tunnel", if reach_is_tailscale() { "check `tailscale funnel status`" } else { "check ngrok is still up" }),
    });

    // The whole bridge is one long-lived WebSocket, so an HTTP 200 is not enough evidence.
    let ws = base.replacen("https://", "wss://", 1);
    let upgraded = std::process::Command::new("curl")
        .args([
            "-sS", "-o", "/dev/null", "-m", "12", "-w", "%{http_code}",
            "-H", "Connection: Upgrade", "-H", "Upgrade: websocket",
            "-H", "Sec-WebSocket-Version: 13",
            "-H", "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==",
            base,
        ])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    out.push(match upgraded.as_deref() {
        Some("101") => Check::ok("websocket", "upgrade accepted"),
        Some(other) => Check::fail(
            "websocket",
            format!("tunnel answered {other}, not 101"),
            format!("the tunnel is not passing websockets through to {ws}"),
        ),
        None => Check::fail("websocket", "no answer", "check ngrok is still up"),
    });
    out
}

/// `mars pair --check` — the preflight alone, so it can be run without starting anything.
pub fn check_main(session_arg: Option<String>) -> Result<()> {
    let session = resolve_session(session_arg).ok();
    println!();
    println!("  \x1b[38;5;208mRover\x1b[0m · preflight");
    println!();
    let bridge = preflight_bridge(session.as_deref());
    print_checks("bridge", &bridge);
    println!();
    // Probe for real here: `--check` is the one place a developer explicitly asked us to find out,
    // so spending one tiny turn to answer "can the manager actually run" is what they came for.
    print_checks("manager", &preflight_manager(true));
    println!();
    if bridge.iter().any(|c| c.failed()) {
        anyhow::bail!("bridge preflight failed — fix the ✗ lines above, then `mars pair`");
    }
    // A bridge may already BE up, and this is where somebody asks "is this working". Answering
    // "ready to start one" is wrong when one is running on a tunnel that no longer carries
    // anything — precisely the case where every local signal reads fine.
    match tunnel_state() {
        TunnelState::Ours(base) => {
            match tunnel_answers(&base) {
                Ok(()) => println!("  a bridge is already live at {base}, and it answers from outside"),
                Err(why) => {
                    println!("  a bridge is already live at {base}");
                    println!("{}", tunnel_warning(&why));
                }
            }
            return Ok(());
        }
        // Say whose agent it is and leave it alone. This case used to print "a bridge is already
        // live at <somebody else's URL>" and then a restart remedy for an agent Mars never
        // started.
        TunnelState::Foreign { api, addrs, port_match } => {
            println!("  ⚠  {}", foreign_agent_note(&api, &addrs, port_match.as_deref()));
            println!();
        }
        TunnelState::None => {}
    }
    println!("  ready — run `mars pair` to bring the bridge up");
    Ok(())
}

/// `mars pair --link` — just the pairing URL, for when a camera will not focus.
pub fn link_main(session_arg: Option<String>) -> Result<()> {
    let session = resolve_session(session_arg)?;
    let base = running_tunnel_url()
        .ok_or_else(|| anyhow!("no bridge is running — start one with `mars pair`"))?;
    if let Err(why) = tunnel_answers(&base) {
        eprintln!("{}", tunnel_warning(&why));
    }
    println!("{}", pair_link(&session, &base, "rover")?);
    Ok(())
}
