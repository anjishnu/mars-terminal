//! BRING YOUR OWN SPEECH KEY. Rover's talk slot uses the phone's own recogniser, which is free and
//! often wrong about exactly the words that matter here — file names, flags, identifiers. A person
//! can connect a key for a better recogniser (Groq, Cloudflare Workers AI or ElevenLabs), and the
//! phone then sends the clip it recorded while talk was held; this machine adds the key and the
//! workspace's own words and asks the provider.
//!
//! THE KEY LIVES HERE AND NOWHERE ELSE. It is pasted once on the phone, crosses the bridge once,
//! is checked with the provider and kept in `speech.json` (0600). Nothing in this module ever puts
//! it in a frame going back: the phone learns the provider, when it was checked, and words.
//!
//! Every provider is an upload after release, so all three fit one shape. Cloudflare can also be
//! streamed to WHILE talk is held (`live`, further down): a second verb beside `transcribe`, not a
//! change to this one.

// The bridge (`serve.rs`, behind `web`) is the only caller outside the selfcheck.
#![cfg_attr(not(feature = "web"), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(feature = "web")]
use std::{net::TcpStream, sync::mpsc, time::Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Groq,
    Cloudflare,
    ElevenLabs,
}

impl Provider {
    pub fn parse(s: &str) -> Option<Provider> {
        match s {
            "groq" => Some(Provider::Groq),
            "cloudflare" => Some(Provider::Cloudflare),
            "elevenlabs" => Some(Provider::ElevenLabs),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Groq => "groq",
            Provider::Cloudflare => "cloudflare",
            Provider::ElevenLabs => "elevenlabs",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Provider::Groq => "Groq",
            Provider::Cloudflare => "Cloudflare Workers AI",
            Provider::ElevenLabs => "ElevenLabs",
        }
    }
}

/// What `speech.json` holds. `key` is absent when the choice is "the Groq key this machine already
/// has" — read from where Mars already keeps it at each use, so there is no second copy to drift.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Saved {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Cloudflare's account id. Not secret, but only ever needed here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub checked_ts: u64,
    /// What the check learned that is worth showing: "free tier · 9,400 credits left".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub fn store_path() -> Option<PathBuf> {
    crate::config::speech_json_path()
}

pub fn load_from(path: &Path) -> Option<Saved> {
    let s: Saved = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Provider::parse(&s.provider).map(|_| s)
}

/// Private BEFORE it holds anything: the temp file is restricted while empty, then filled, then
/// renamed over the old one, so the key is never on disk under a looser mode, even for a moment.
pub fn save_to(path: &Path, s: &Saved) -> anyhow::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, b"")?;
    crate::sys::fsperm::restrict_file(&tmp)?;
    std::fs::write(&tmp, serde_json::to_string_pretty(s)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn clear_at(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// What the phone may know. Built field by field from `Saved` — never by serialising it — so a
/// field added to the file later cannot reach the phone by accident.
/// `groq_from` is where this machine's own Groq key was found, if anywhere (`groq_key_from`).
pub fn status_json(saved: Option<&Saved>, groq_from: Option<&str>, state: &str, error: Option<&str>) -> serde_json::Value {
    let p = saved.and_then(|s| Provider::parse(&s.provider));
    serde_json::json!({
        "t": "speech",
        "state": state,
        "provider": p.map(Provider::as_str),
        "label": p.map(Provider::label),
        "source": saved.map(|s| if s.key.is_some() { "pasted" } else { "machine" }),
        "checkedTs": saved.map(|s| s.checked_ts),
        "note": saved.and_then(|s| s.note.clone()),
        "machineGroq": groq_from.is_some(),
        "groqFrom": groq_from,
        // Whether this bridge can be streamed to while talk is held (`live`).
        "live": p == Some(Provider::Cloudflare),
        // So the phone can tell "too old for this" from "not set up" without guessing.
        "version": env!("CARGO_PKG_VERSION"),
        "error": error,
    })
}

/// Why a provider call failed, in the four words the phone has a line for.
pub struct Failure {
    /// `key` (refused the key), `limit` (quota or rate), `offline` (never reached it), `provider`.
    /// A live session has a fifth, `timeout`: one side went quiet.
    pub reason: &'static str,
    pub detail: String,
    /// Cloudflare's free daily allowance is spent: the one `limit` that a minute's wait won't lift.
    pub daily: bool,
}

impl Failure {
    pub fn new(reason: &'static str, detail: impl Into<String>) -> Failure {
        Failure { reason, detail: detail.into(), daily: false }
    }
}

/// One HTTP call, built without sending so the shape can be checked without a network. No `Debug`:
/// the headers hold the key.
pub struct Request {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

const GROQ: &str = "https://api.groq.com/openai/v1";
const ELEVEN: &str = "https://api.elevenlabs.io/v1";
const GROQ_MODEL: &str = "whisper-large-v3";
const ELEVEN_MODEL: &str = "scribe_v2";
const CF_MODEL: &str = "@cf/openai/whisper-large-v3-turbo";
/// Whisper reads at most 224 prompt tokens (Groq and Cloudflare both run Whisper).
const PROMPT_TOKENS: usize = 224;
/// ElevenLabs bills a 20-second minimum on any request with more than 100 keyterms, and 20% extra
/// for any at all; fifty is plenty for one workspace's words.
const ELEVEN_KEYTERMS: usize = 50;

fn bearer(key: &str) -> (&'static str, String) {
    ("Authorization", format!("Bearer {key}"))
}

/// Cloudflare's account id goes into the URL path, so it is held to the alphabet an id has.
fn sane_account(a: &str) -> Option<&str> {
    let a = a.trim();
    (!a.is_empty() && a.len() <= 64 && a.chars().all(|c| c.is_ascii_alphanumeric())).then_some(a)
}

fn cf_url(account: &str) -> String {
    format!("https://api.cloudflare.com/client/v4/accounts/{account}/ai/run/{CF_MODEL}")
}

pub fn groq_check(key: &str) -> Request {
    Request { method: "GET", url: format!("{GROQ}/models"), headers: vec![bearer(key)], body: Vec::new() }
}

pub fn groq_transcribe(key: &str, audio: &[u8], mime: &str, prompt: &str, boundary: &str) -> Request {
    let mut fields = vec![("model", GROQ_MODEL), ("response_format", "json"), ("temperature", "0")];
    if !prompt.is_empty() {
        fields.push(("prompt", prompt));
    }
    Request {
        method: "POST",
        url: format!("{GROQ}/audio/transcriptions"),
        headers: vec![bearer(key), ("Content-Type", format!("multipart/form-data; boundary={boundary}"))],
        body: multipart(boundary, &fields, audio, mime),
    }
}

pub fn cloudflare_transcribe(account: &str, token: &str, audio: &[u8], prompt: &str) -> Request {
    let mut body = serde_json::json!({ "audio": B64.encode(audio) });
    if !prompt.is_empty() {
        body["initial_prompt"] = serde_json::json!(prompt);
    }
    Request {
        method: "POST",
        url: cf_url(account),
        headers: vec![bearer(token), ("Content-Type", "application/json".into())],
        body: body.to_string().into_bytes(),
    }
}

pub fn elevenlabs_check(key: &str) -> Request {
    Request {
        method: "GET",
        url: format!("{ELEVEN}/user/subscription"),
        headers: vec![("xi-api-key", key.to_string())],
        body: Vec::new(),
    }
}

pub fn elevenlabs_transcribe(key: &str, audio: &[u8], mime: &str, keyterms: &[String], boundary: &str) -> Request {
    let mut fields = vec![("model_id", ELEVEN_MODEL), ("tag_audio_events", "false")];
    // A list in a multipart form is the field repeated — how ElevenLabs' own SDKs send it.
    for k in keyterms.iter().take(ELEVEN_KEYTERMS) {
        fields.push(("keyterms", k.as_str()));
    }
    Request {
        method: "POST",
        url: format!("{ELEVEN}/speech-to-text"),
        headers: vec![
            ("xi-api-key", key.to_string()),
            ("Content-Type", format!("multipart/form-data; boundary={boundary}")),
        ],
        body: multipart(boundary, &fields, audio, mime),
    }
}

/// The clip's file name tells the provider its container; the phone's recorder decides which.
fn clip_name(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or("").trim() {
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "audio/aac" => "clip.m4a",
        "audio/ogg" => "clip.ogg",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "clip.wav",
        _ => "clip.webm",
    }
}

pub fn multipart(boundary: &str, fields: &[(&str, &str)], file: &[u8], mime: &str) -> Vec<u8> {
    let mut b = Vec::with_capacity(file.len() + 512);
    for (k, v) in fields {
        b.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    let ctype = mime.split(';').next().unwrap_or("").trim();
    let ctype = if ctype.is_empty() { "application/octet-stream" } else { ctype };
    b.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\nContent-Type: {ctype}\r\n\r\n",
            clip_name(mime)
        )
        .as_bytes(),
    );
    b.extend_from_slice(file);
    b.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    b
}

fn boundary() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("mars-speech-{n:x}")
}

/// One second of 16 kHz mono silence. Cloudflare has no endpoint that proves a token may RUN a
/// model — `tokens/verify` passes a token without the Workers AI permission — so the check is a
/// real, tiny transcription.
pub fn silent_wav() -> Vec<u8> {
    let (rate, samples) = (16_000u32, 16_000u32);
    let data = samples * 2;
    let mut w = Vec::with_capacity(44 + data as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes()); // PCM
    w.extend_from_slice(&1u16.to_le_bytes()); // mono
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data.to_le_bytes());
    w.resize(44 + data as usize, 0);
    w
}

/// Send, and sort the outcome into the phone's four reasons. The provider's own message is kept as
/// detail — with the key cut out of it, in case a provider ever echoes what it was sent.
pub fn send(req: &Request, secret: &str, timeout: Duration) -> Result<String, Failure> {
    let mut r = ureq::request(req.method, &req.url).timeout(timeout);
    for (k, v) in &req.headers {
        r = r.set(k, v);
    }
    let res = if req.method == "GET" { r.call() } else { r.send_bytes(&req.body) };
    let scrub = |s: String| if secret.is_empty() { s } else { s.replace(secret, "…") };
    match res {
        Ok(resp) => resp.into_string().map_err(|e| Failure::new("offline", scrub(e.to_string()))),
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            let reason = match code {
                401 | 403 => "key",
                402 | 429 => "limit",
                _ => "provider",
            };
            Err(Failure::new(reason, scrub(format!("HTTP {code}: {}", error_message(&body)))))
        }
        Err(e) => Err(Failure::new("offline", scrub(e.to_string()))),
    }
}

/// The human sentence in a provider's error body, whichever of the three shapes it came in.
fn error_message(body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let m = v["error"]["message"].as_str()
        .or_else(|| v["detail"]["message"].as_str())
        .or_else(|| v["detail"].as_str())
        .or_else(|| v["errors"][0]["message"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| body.chars().take(120).collect());
    m.chars().take(160).collect()
}

/// The words, from whichever response shape this provider answers in.
pub fn text_of(p: Provider, body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let t = match p {
        Provider::Cloudflare => v["result"]["text"].as_str().or_else(|| v["result"]["transcription_info"]["text"].as_str()),
        _ => v["text"].as_str(),
    }?;
    Some(t.trim().to_string())
}

/// ElevenLabs' subscription answer, as one line for Settings.
pub fn eleven_note(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let left = v["character_limit"].as_u64()?.saturating_sub(v["character_count"].as_u64()?);
    let tier = v["tier"].as_str().unwrap_or("current");
    Some(format!("{tier} plan · {left} credits left"))
}

/// Check a key with its provider. Ok carries the note worth showing, if the check learned one.
/// Ask the linked provider again, now, and time it: what "Test" on the phone and `mars speech test`
/// run. The key is the saved one, or the machine's Groq key when that is what was linked.
pub fn test_linked(saved: &Saved, machine_groq: Option<String>) -> Result<(Provider, u128), Failure> {
    let p = Provider::parse(&saved.provider).ok_or_else(|| Failure::new("key", "the saved provider is not one Mars knows"))?;
    let key = saved
        .key
        .clone()
        .or(machine_groq.filter(|_| p == Provider::Groq))
        .ok_or_else(|| Failure::new("key", "the Groq key this machine had is gone — link again"))?;
    let t = std::time::Instant::now();
    check(p, &key, saved.account.as_deref())?;
    Ok((p, t.elapsed().as_millis()))
}

pub fn check(p: Provider, key: &str, account: Option<&str>) -> Result<Option<String>, Failure> {
    let t = Duration::from_secs(15);
    match p {
        Provider::Groq => send(&groq_check(key), key, t).map(|_| None),
        Provider::ElevenLabs => send(&elevenlabs_check(key), key, t).map(|b| eleven_note(&b)),
        Provider::Cloudflare => {
            let acct = account.and_then(sane_account).ok_or_else(|| Failure::new("key", "the account id looks wrong"))?;
            send(&cloudflare_transcribe(acct, key, &silent_wav(), ""), key, t).map(|_| None).map_err(|mut f| {
                if f.reason == "key" {
                    f.detail = format!("{} — the token needs Workers AI Read and Workers AI Edit", f.detail);
                }
                f
            })
        }
    }
}

/// The key to use for a saved choice: the pasted one, or this machine's Groq key read now.
fn key_of(s: &Saved) -> Option<String> {
    s.key.clone().or_else(|| (s.provider == "groq").then(crate::integration::groq_key).flatten())
}

pub fn transcribe(s: &Saved, audio: &[u8], mime: &str, hints: &[String]) -> Result<String, Failure> {
    let p = Provider::parse(&s.provider).ok_or_else(|| Failure::new("key", "no speech key"))?;
    let key = key_of(s).ok_or_else(|| Failure::new("key", "no speech key"))?;
    let t = Duration::from_secs(20);
    let req = match p {
        Provider::Groq => groq_transcribe(&key, audio, mime, &whisper_prompt(hints), &boundary()),
        Provider::ElevenLabs => elevenlabs_transcribe(&key, audio, mime, hints, &boundary()),
        Provider::Cloudflare => {
            let acct = s.account.as_deref().and_then(sane_account).ok_or_else(|| Failure::new("key", "no account id"))?;
            cloudflare_transcribe(acct, &key, audio, &whisper_prompt(hints))
        }
    };
    let body = send(&req, &key, t)?;
    text_of(p, &body).ok_or_else(|| Failure::new("provider", "the answer had no text"))
}

// ── Hint words ──────────────────────────────────────────────────────────────────────────────────

/// A hint fit to send: it came from a manager note or a directory listing, and both are written by
/// things that read untrusted output, so it is filtered like input. The shape is ElevenLabs'
/// keyterm rule, which is the strictest of the three.
fn sane_term(t: &str) -> Option<String> {
    let t: String = t.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`').chars().filter(|c| !c.is_control()).collect();
    let t = t.trim();
    let ok = !t.is_empty()
        && t.chars().count() <= 50
        && t.split_whitespace().count() <= 5
        && !t.contains(['<', '>', '{', '}', '[', ']', '\\']);
    ok.then(|| t.to_string())
}

/// The manager's words first — they were chosen — then the branch and the names in the working
/// directory. De-duplicated without regard to case; at most sixty.
pub fn hints(terms: &[String], local: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    terms
        .iter()
        .chain(local)
        .filter_map(|t| sane_term(t))
        .filter(|t| seen.insert(t.to_lowercase()))
        .take(60)
        .collect()
}

/// Whisper's prompt: as many hints as fit, framed as a sentence. Whisper reads its prompt as the
/// transcript just before the clip, so a bare list primes list-like output and garbles names
/// ("serv.rs"); a sentence that uses them got every identifier right on recorded clips where no
/// prompt and a bare list both missed. Tokens are estimated at one per two bytes, which overcounts
/// the identifiers and words this list holds, so the real count stays under the limit.
pub fn whisper_prompt(hints: &[String]) -> String {
    let Some(first) = hints.first() else { return String::new() };
    let head = format!("We are working in {first}. Names used here: ");
    let mut list = String::new();
    for h in hints {
        let next = head.len() + list.len() + if list.is_empty() { 0 } else { 2 } + h.len() + 1;
        if next.div_ceil(2) > PROMPT_TOKENS {
            break;
        }
        if !list.is_empty() {
            list.push_str(", ");
        }
        list.push_str(h);
    }
    format!("{head}{list}.")
}

/// Cheap facts about where the words will go: the git branch, and the names at the top of the
/// working directory. One directory read and one small file; no process spawned.
pub fn local_terms(cwd: &Path) -> Vec<String> {
    let mut out: Vec<String> = git_branch(cwd).into_iter().collect();
    if let Ok(rd) = std::fs::read_dir(cwd) {
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| !n.starts_with('.') && n.len() <= 40)
            .collect();
        names.sort();
        out.extend(names.into_iter().take(40));
    }
    out
}

fn git_branch(cwd: &Path) -> Option<String> {
    let dir = cwd.ancestors().find(|d| d.join(".git").exists())?;
    let dotgit = dir.join(".git");
    // A worktree's `.git` is a file naming the real git dir.
    let gitdir = if dotgit.is_file() {
        let t = std::fs::read_to_string(&dotgit).ok()?;
        dir.join(t.trim().strip_prefix("gitdir:")?.trim())
    } else {
        dotgit
    };
    let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
    let b = head.trim().strip_prefix("ref: refs/heads/")?;
    (!matches!(b, "main" | "master")).then(|| b.to_string())
}

// ── Live speech ─────────────────────────────────────────────────────────────────────────────────
//
// Cloudflare only. While talk is held the phone sends what the microphone hears, a chunk at a
// time; a thread here relays it to Cloudflare's streaming recogniser over a WebSocket and relays
// the words back as they arrive. The token goes into that one handshake's header and nowhere else.

const LIVE_MODEL: &str = "@cf/deepgram/nova-3";
/// The hint words ride in the handshake's request line, so they get a budget in bytes.
const LIVE_URL_BYTES: usize = 2048;
/// What the phone sends and Cloudflare is told to expect: 16-bit mono at 16 kHz.
const LIVE_BYTES_PER_SEC: usize = 32_000;
/// A chunk is a tenth of a second or so; two seconds is a phone catching up, more is not a chunk.
const LIVE_CHUNK_BYTES: usize = 2 * LIVE_BYTES_PER_SEC;
/// Talk is a sentence or two. A minute is the ceiling on what one press can spend.
const LIVE_MAX_BYTES: usize = 60 * LIVE_BYTES_PER_SEC;

/// Where a non-browser client reaches the streaming recogniser. Cloudflare documents this direct
/// form for another of its WebSocket models and a Worker binding for this one, so this is the one
/// place to change if the address is not what was inferred. The token is no part of it.
fn live_url(account: &str, keyterms: &[String]) -> String {
    let mut u = format!(
        "wss://api.cloudflare.com/client/v4/accounts/{account}/ai/run/{LIVE_MODEL}?encoding=linear16&sample_rate=16000&interim_results=true&smart_format=true"
    );
    for k in keyterms {
        let escaped: String = k
            .bytes()
            .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect();
        if u.len() + "&keyterm=".len() + escaped.len() > LIVE_URL_BYTES {
            break;
        }
        u.push_str("&keyterm=");
        u.push_str(&escaped);
    }
    u
}

/// The address to dial for a saved choice, and the token to present there. Live speech is
/// Cloudflare's alone, so any other choice is `key`: there is no key here that could do it.
fn live_target<'a>(saved: Option<&'a Saved>, hints: &[String]) -> Result<(String, &'a str), Failure> {
    let s = saved
        .filter(|s| s.provider == Provider::Cloudflare.as_str())
        .ok_or_else(|| Failure::new("key", "live speech needs a Cloudflare key linked on this machine"))?;
    match (s.account.as_deref().and_then(sane_account), s.key.as_deref()) {
        (Some(account), Some(token)) => Ok((live_url(account, hints), token)),
        _ => Err(Failure::new("key", "the saved Cloudflare token or account id is missing — link again")),
    }
}

/// Everything heard so far in one live session: the stretches the recogniser has settled, then its
/// current guess at the stretch it is still listening to, which the next frame replaces.
#[derive(Default)]
struct Heard {
    settled: String,
    interim: String,
}

impl Heard {
    /// Take one frame from the recogniser; true when the words changed or more of them settled.
    /// Anything that is not a result (metadata, an event this was not written for) is ignored.
    fn take(&mut self, frame: &str) -> bool {
        let v: serde_json::Value = serde_json::from_str(frame).unwrap_or_default();
        let (Some("Results"), Some(t), Some(settled)) =
            (v["type"].as_str(), v["channel"]["alternatives"][0]["transcript"].as_str(), v["is_final"].as_bool())
        else {
            return false;
        };
        let before = (self.words(), self.settled.len());
        self.interim.clear();
        let into = if settled { &mut self.settled } else { &mut self.interim };
        if !into.is_empty() && !t.trim().is_empty() {
            into.push(' ');
        }
        into.push_str(t.trim());
        (self.words(), self.settled.len()) != before
    }

    /// How many of the words, from the first, are settled: the phone draws the rest as still open.
    fn settled_words(&self) -> usize {
        self.settled.split_whitespace().count()
    }

    fn words(&self) -> String {
        format!("{} {}", self.settled, self.interim).trim().to_string()
    }
}

/// Why Cloudflare refused the handshake. Two of its refusals are both "not now" and the phone
/// treats them differently — a spent daily allowance is over until tomorrow, a busy moment is
/// worth another try — so each gets its own sentence, and only the first is `daily`.
fn live_refusal(status: u16, body: &str) -> Failure {
    let code = serde_json::from_str::<serde_json::Value>(body).ok().and_then(|v| v["errors"][0]["code"].as_u64());
    let said = || format!("HTTP {status}: {}", error_message(body));
    match (code, status) {
        (Some(3036), _) => Failure { daily: true, ..Failure::new("limit", "Cloudflare's free daily allowance is used up") },
        (Some(3040), _) => Failure::new("limit", "Cloudflare is busy"),
        (_, 401 | 403) => Failure::new("key", said()),
        (_, 402 | 429) => Failure::new("limit", said()),
        _ => Failure::new("provider", said()),
    }
}

fn live_frame(id: &str, mut v: serde_json::Value) -> String {
    v["t"] = "speech.live".into();
    v["id"] = id.into();
    v.to_string()
}

pub fn live_failed(id: &str, f: &Failure) -> String {
    let mut v = serde_json::json!({ "state": "failed", "reason": f.reason, "error": f.detail });
    if f.daily {
        v["daily"] = true.into();
    }
    live_frame(id, v)
}

/// What the bridge hands a live session, in the order the phone sent it. The queue is also where
/// audio waits while Cloudflare's connection is still opening, so nothing said early is lost.
pub enum LiveIn {
    /// A chunk of audio, still the base64 it crossed the bridge as.
    Audio(String),
    /// Talk was let go: flush, collect the last words, answer `done`.
    Stop,
    /// Abandoned: say nothing more. The bridge letting go of its end before `Stop` means the same.
    Drop,
}

/// One live session, start to finish, on the thread it is called from. Every frame for the phone
/// goes out on `out`, and a session that fails says so there.
#[cfg(feature = "web")]
pub fn live(saved: Option<&Saved>, id: &str, hints: &[String], rx: &mpsc::Receiver<LiveIn>, out: &mpsc::Sender<String>) {
    let run = live_target(saved, hints).and_then(|(url, token)| live_session(&url, token, id, rx, out));
    if let Err(f) = run {
        let _ = out.send(live_failed(id, &f));
    }
}

/// The session itself, with its address handed in so the selfcheck can stand in for Cloudflare.
#[cfg(feature = "web")]
fn live_session(url: &str, token: &str, id: &str, rx: &mpsc::Receiver<LiveIn>, out: &mpsc::Sender<String>) -> Result<(), Failure> {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    use std::net::ToSocketAddrs;
    use tungstenite::{client::IntoClientRequest, Error as WsError, HandshakeError, Message};

    // Nothing Cloudflare or the socket says reaches the phone with the token in it.
    let scrub = |s: String| s.replace(token, "…");
    let offline = |e: &dyn std::fmt::Display| Failure::new("offline", scrub(e.to_string()));
    let connect = Duration::from_secs(4);
    let mut quiet = Instant::now();

    let mut req = url.into_client_request().map_err(|e| Failure::new("provider", scrub(e.to_string())))?;
    let bearer = format!("Bearer {token}").parse().map_err(|_| Failure::new("key", "the saved token is not one a header can carry"))?;
    req.headers_mut().insert("Authorization", bearer);
    let host = req.uri().host().unwrap_or_default().to_string();
    let port = req.uri().port_u16().unwrap_or(if req.uri().scheme_str() == Some("wss") { 443 } else { 80 });
    let tcp = (host.as_str(), port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.find_map(|a| TcpStream::connect_timeout(&a, connect).ok()))
        .ok_or_else(|| Failure::new("offline", "this machine could not reach Cloudflare"))?;
    tcp.set_nodelay(true).ok();
    tcp.set_read_timeout(Some(connect)).ok();
    tcp.set_write_timeout(Some(connect)).ok();
    // A second handle on the same socket. tungstenite takes the first and may put TLS around it;
    // a timeout belongs to the socket, so this one can still shorten it once the handshake is done.
    let socket = tcp.try_clone().map_err(|e| offline(&e))?;
    let mut ws = match tungstenite::client_tls(req, tcp) {
        Ok((ws, _)) => ws,
        // A refusal is an HTTP answer where the upgrade should be. Its body is whatever arrived
        // with the headers, which for a short JSON error is normally all of it.
        Err(HandshakeError::Failure(WsError::Http(resp))) => {
            let body = resp.body().as_deref().map(String::from_utf8_lossy).unwrap_or_default();
            let f = live_refusal(resp.status().as_u16(), &body);
            return Err(Failure { detail: scrub(f.detail), ..f });
        }
        Err(HandshakeError::Interrupted(_)) => return Err(Failure::new("timeout", "Cloudflare did not answer in time")),
        Err(HandshakeError::Failure(WsError::Io(e))) => return Err(offline(&e)),
        Err(HandshakeError::Failure(e)) => return Err(Failure::new("provider", scrub(e.to_string()))),
    };
    // From here the thread alternates: send what the phone has queued, then listen briefly.
    socket.set_read_timeout(Some(Duration::from_millis(20))).ok();

    let say = |v: serde_json::Value| {
        let _ = out.send(live_frame(id, v));
    };
    let mut heard = Heard::default();
    let (mut opened, mut sent) = (false, 0usize);
    // Set once the stream has been told to finish: how long to wait for Cloudflare's last words.
    let mut closing: Option<Instant> = None;
    loop {
        loop {
            let finish = match rx.try_recv() {
                Ok(LiveIn::Audio(b64)) if closing.is_none() => {
                    quiet = Instant::now();
                    let pcm = B64
                        .decode(&b64)
                        .ok()
                        .filter(|p| p.len() <= LIVE_CHUNK_BYTES)
                        .ok_or_else(|| Failure::new("provider", "an audio chunk did not arrive whole"))?;
                    sent += pcm.len();
                    // Never an empty frame: Deepgram can take one for the end of the stream.
                    if !pcm.is_empty() {
                        ws.send(Message::Binary(pcm)).map_err(|e| offline(&e))?;
                    }
                    sent >= LIVE_MAX_BYTES
                }
                Ok(LiveIn::Audio(_)) => false,
                Ok(LiveIn::Stop) => true,
                Ok(LiveIn::Drop) => return Ok(()),
                // Let go of before `Stop`, the session was replaced or its phone left. After it,
                // the bridge has merely moved on and the last words are still owed.
                Err(mpsc::TryRecvError::Disconnected) if closing.is_none() => return Ok(()),
                Err(_) => break,
            };
            if finish && closing.is_none() {
                // Deepgram's convention, and best effort: it sends what it still holds and closes.
                // If it does not, the wait below ends and the words already here are the answer.
                let _ = ws.send(Message::Text(r#"{"type":"CloseStream"}"#.into()));
                closing = Some(Instant::now() + Duration::from_millis(1500));
            }
        }
        // Said after the queue's first pass, so a session dropped while connecting says nothing.
        if !opened {
            opened = true;
            say(serde_json::json!({ "state": "open" }));
        }
        if closing.is_none() && quiet.elapsed() >= Duration::from_secs(10) {
            return Err(Failure::new("timeout", "no audio arrived for ten seconds"));
        }
        let over = match ws.read() {
            Ok(Message::Text(t)) => {
                if heard.take(&t) {
                    say(serde_json::json!({ "words": heard.words(), "settled": heard.settled_words() }));
                }
                false
            }
            Ok(Message::Close(why)) if closing.is_none() => {
                let why: String = why.map(|c| c.reason.chars().take(160).collect()).unwrap_or_default();
                return Err(Failure::new("provider", scrub(format!("Cloudflare closed the connection {why}").trim().to_string())));
            }
            Ok(Message::Close(_)) => true,
            Ok(_) => false,
            Err(WsError::Io(e)) if matches!(e.kind(), WouldBlock | TimedOut) => false,
            Err(e) if closing.is_none() => return Err(offline(&e)),
            Err(_) => true,
        };
        if over || closing.is_some_and(|until| Instant::now() >= until) {
            break;
        }
    }
    say(serde_json::json!({ "state": "done", "text": heard.words() }));
    Ok(())
}

/// The headless checks for this module: the store, the hint trimming, and the request shapes.
/// Pure — no provider is ever called.
pub fn selfcheck() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("mars-selfcheck-speech-{}", std::process::id()));
    let path = dir.join("speech.json");
    let secret = "sk-selfcheck-not-a-real-key";
    let saved = Saved {
        provider: "groq".into(),
        key: Some(secret.into()),
        account: None,
        checked_ts: 7,
        note: None,
    };
    save_to(&path, &saved)?;
    if cfg!(unix) {
        assert_eq!(crate::sys::fsperm::mode(&path), Some(0o600), "speech.json is readable by others");
    }
    assert!(load_from(&path).as_ref() == Some(&saved), "speech.json did not round-trip");
    let status = status_json(load_from(&path).as_ref(), None, "connected", None).to_string();
    assert!(!status.contains(secret), "the speech key reached a frame meant for the phone");
    assert!(status.contains("\"provider\":\"groq\"") && status.contains("\"source\":\"pasted\""));
    let machine = Saved { key: None, ..saved.clone() };
    let with_groq = status_json(Some(&machine), Some("GROQ_API_KEY"), "connected", None);
    assert!(with_groq["source"] == "machine" && with_groq["machineGroq"] == true && with_groq["groqFrom"] == "GROQ_API_KEY");
    assert_eq!(with_groq["version"], env!("CARGO_PKG_VERSION"), "the phone can't tell an old Mars from an unset one");
    let gone = test_linked(&machine, None).err().map(|f| f.reason);
    assert_eq!(gone, Some("key"), "a machine link with no machine key must say so, not call out");
    clear_at(&path);
    assert!(load_from(&path).is_none(), "clearing left the key behind");
    std::fs::write(&path, r#"{"provider":"nope","checked_ts":1}"#)?;
    assert!(load_from(&path).is_none(), "an unknown provider loaded");
    // Local facts: the branch (not main) and the visible names, no dotfiles.
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".git"))?;
    std::fs::create_dir_all(repo.join("src"))?;
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/speech-keys\n")?;
    std::fs::write(repo.join("Cargo.toml"), "")?;
    std::fs::write(repo.join(".env"), "")?;
    assert_eq!(local_terms(&repo.join("src")), ["speech-keys"]);
    assert_eq!(local_terms(&repo), ["speech-keys", "Cargo.toml", "src"]);
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    assert_eq!(local_terms(&repo), ["Cargo.toml", "src"]);
    let _ = std::fs::remove_dir_all(&dir);

    // The manager's `terms:` line, read the way the workspace notes are written.
    let doc = "---\nsource: agent\nterms: [serve.rs, BIN_MIRROR, \"cargo selfcheck\", ngrok]\nactions:\n  - {id: a, label: \"b\"}\n---\n\nbody\n";
    assert_eq!(crate::manager::terms_of_doc(doc), ["serve.rs", "BIN_MIRROR", "cargo selfcheck", "ngrok"]);
    assert_eq!(crate::manager::terms_of_doc("---\nterms: a, b\n---\n"), ["a", "b"]);
    assert!(crate::manager::terms_of_doc("---\nsource: agent\n---\n").is_empty());
    assert!(crate::manager::terms_of_doc("no frontmatter").is_empty());

    // Hints: manager first, de-duplicated, untrusted shapes dropped, Whisper's budget kept.
    let terms: Vec<String> = ["serve.rs", "BIN_MIRROR", "a {template}", "one two three four five six"].map(String::from).into();
    let local: Vec<String> = ["Serve.rs".into(), "Cargo.toml".into(), "x\u{1b}[2J".into(), "fix\u{7}-it".into()].into();
    assert_eq!(hints(&terms, &local), ["serve.rs", "BIN_MIRROR", "Cargo.toml", "fix-it"]);
    let many: Vec<String> = (0..200).map(|i| format!("identifier_{i}")).collect();
    let p = whisper_prompt(&hints(&many, &[]));
    assert!(p.len().div_ceil(2) <= PROMPT_TOKENS && p.len() > 300, "the Whisper prompt is not near its budget: {}", p.len());
    assert!(p.starts_with("We are working in identifier_0. Names used here: identifier_0, identifier_1"));
    assert!(p.ends_with('.') && whisper_prompt(&[]).is_empty());
    assert_eq!(hints(&many, &[]).len(), 60);

    // Requests: the right endpoint, the key only in a header, never in the URL.
    let g = groq_transcribe(secret, b"AUDIO", "audio/webm;codecs=opus", "serve.rs", "B");
    let gb = String::from_utf8_lossy(&g.body).to_string();
    assert_eq!(g.url, "https://api.groq.com/openai/v1/audio/transcriptions");
    assert!(gb.contains("name=\"model\"\r\n\r\nwhisper-large-v3\r\n") && gb.contains("name=\"prompt\"\r\n\r\nserve.rs\r\n"));
    assert!(gb.contains("filename=\"clip.webm\"\r\nContent-Type: audio/webm\r\n\r\nAUDIO\r\n--B--\r\n"));
    assert!(g.headers.iter().any(|(k, v)| *k == "Authorization" && v == &format!("Bearer {secret}")));
    let e = elevenlabs_transcribe(secret, b"A", "audio/mp4", &many, "B");
    let eb = String::from_utf8_lossy(&e.body).to_string();
    assert_eq!(eb.matches("name=\"keyterms\"").count(), ELEVEN_KEYTERMS);
    assert!(eb.contains("scribe_v2") && eb.contains("filename=\"clip.m4a\""));
    assert!(e.headers.iter().any(|(k, v)| *k == "xi-api-key" && v == secret));
    let c = cloudflare_transcribe("abc123", secret, &silent_wav(), "serve.rs");
    let cj: serde_json::Value = serde_json::from_slice(&c.body)?;
    assert_eq!(c.url, "https://api.cloudflare.com/client/v4/accounts/abc123/ai/run/@cf/openai/whisper-large-v3-turbo");
    assert_eq!(cj["initial_prompt"], "serve.rs");
    assert_eq!(B64.decode(cj["audio"].as_str().unwrap_or_default())?.len(), 44 + 32_000);
    for r in [&g, &e, &c, &groq_check(secret), &elevenlabs_check(secret)] {
        assert!(!r.url.contains(secret), "a key went into a URL");
    }
    assert!(sane_account("abc/../x").is_none() && sane_account("0123abcd").is_some());

    // Answers and errors.
    assert_eq!(text_of(Provider::Groq, r#"{"text":" hi "}"#).as_deref(), Some("hi"));
    assert_eq!(text_of(Provider::Cloudflare, r#"{"result":{"text":"hi"},"success":true}"#).as_deref(), Some("hi"));
    assert_eq!(eleven_note(r#"{"tier":"free","character_count":600,"character_limit":10000}"#).as_deref(), Some("free plan · 9400 credits left"));

    // Live speech. Only a Cloudflare link can do it, and the status says so.
    let cf = Saved { provider: "cloudflare".into(), account: Some("abc123".into()), ..saved.clone() };
    assert!(status_json(Some(&cf), None, "connected", None)["live"] == true && status_json(Some(&saved), None, "connected", None)["live"] == false);
    // The address: hint words escaped, the token nowhere in it, the account held to an id's alphabet.
    let (url, token) = live_target(Some(&cf), &["serve.rs".into(), "cargo selfcheck".into()]).map_err(|f| anyhow::anyhow!(f.detail))?;
    assert_eq!(
        url,
        "wss://api.cloudflare.com/client/v4/accounts/abc123/ai/run/@cf/deepgram/nova-3?encoding=linear16&sample_rate=16000&interim_results=true&smart_format=true&keyterm=serve.rs&keyterm=cargo%20selfcheck"
    );
    assert!(token == secret && !url.contains(secret), "the token went into the live address");
    assert!(live_url("abc123", &hints(&many, &[])).len() <= LIVE_URL_BYTES);
    let reason = |s: Option<&Saved>| live_target(s, &[]).err().map(|f| f.reason);
    assert_eq!(reason(Some(&Saved { account: Some("abc/../x".into()), ..cf.clone() })), Some("key"));
    assert_eq!(reason(Some(&saved)), Some("key"), "live speech was offered on a Groq key");
    assert_eq!(reason(None), Some("key"));
    // The words: an interim is replaced by the next frame, a settled stretch stays.
    let result = |t: &str, settled: bool| {
        serde_json::json!({ "type": "Results", "channel": { "alternatives": [{ "transcript": t }] }, "is_final": settled }).to_string()
    };
    let mut heard = Heard::default();
    assert!(heard.take(&result("open serve", false)) && heard.words() == "open serve");
    assert!(heard.take(&result("open serve.rs", false)) && heard.words() == "open serve.rs");
    assert!(heard.take(&result("Open serve.rs.", true)) && heard.words() == "Open serve.rs.");
    assert!(heard.take(&result("and fix", false)) && heard.words() == "Open serve.rs. and fix");
    assert_eq!(heard.settled_words(), 2);
    assert!(!heard.take(&result("and fix", false)), "an unchanged interim was reported as new words");
    assert!(heard.take(&result("And fix it.", true)) && heard.words() == "Open serve.rs. And fix it.");
    assert!(!heard.take(r#"{"type":"Metadata","duration":2.1}"#) && !heard.take("not json") && !heard.take(&result("", true)));
    // A stretch that settles exactly as it stood changes no word, and the phone still has to hear of it.
    let mut same = Heard::default();
    assert!(same.take(&result("and fix", false)) && same.take(&result("and fix", true)) && same.settled_words() == 2);
    // The refusals: both limits are `limit`, each says which, and only the daily one is `daily`.
    let spent = live_refusal(429, r#"{"errors":[{"code":3036,"message":"You have used up your daily free allocation of 10,000 neurons"}]}"#);
    let busy = live_refusal(429, r#"{"errors":[{"code":3040,"message":"Capacity temporarily exceeded"}]}"#);
    assert!(spent.reason == "limit" && spent.daily && spent.detail.contains("daily allowance"));
    assert!(busy.reason == "limit" && !busy.daily && busy.detail.contains("busy"));
    assert!(live_failed("a1", &spent).contains("\"daily\":true") && !live_failed("a1", &busy).contains("daily"));
    assert_eq!(live_refusal(401, r#"{"errors":[{"code":10000,"message":"Authentication error"}]}"#).reason, "key");
    assert_eq!(live_refusal(403, "").reason, "key");
    assert_eq!(live_refusal(429, "").reason, "limit");
    assert_eq!(live_refusal(500, "oops").reason, "provider");

    // A real HTTP exchange against a local stub: a refused key is `key`, and the detail never
    // carries the key even when the provider echoes it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let stub = std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let body = format!("{{\"error\":{{\"message\":\"Invalid API Key {secret}\"}}}}");
            let _ = write!(s, "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    let mut req = groq_check(secret);
    req.url = format!("http://{addr}/openai/v1/models");
    match send(&req, secret, Duration::from_secs(5)) {
        Err(f) => {
            assert_eq!(f.reason, "key");
            assert!(f.detail.contains("Invalid API Key") && !f.detail.contains(secret), "detail: {}", f.detail);
        }
        Ok(_) => panic!("a 401 was taken for success"),
    }
    let _ = stub.join();
    Ok(())
}

/// A live session's plumbing, run against stand-ins on this machine. NOT evidence that Cloudflare
/// works: no request leaves 127.0.0.1, and the stand-in speaks plain `ws://` and only the frames
/// Cloudflare's documentation describes. What it does show is ours — audio queued before the
/// socket opened goes out first and in order, the token travels in the header, and the phone is
/// told `open`, then the words as they change, then `done`.
#[cfg(feature = "web")]
pub fn live_selfcheck() -> anyhow::Result<()> {
    use std::io::{Read, Write};
    use tungstenite::Message;
    let secret = "cf-selfcheck-not-a-real-token";
    let result = |t: &str, settled: bool| {
        Message::Text(serde_json::json!({ "type": "Results", "channel": { "alternatives": [{ "transcript": t }] }, "is_final": settled }).to_string())
    };

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let stand_in = std::thread::spawn(move || -> anyhow::Result<(String, Vec<u8>)> {
        let mut auth = String::new();
        let mut ws = tungstenite::accept_hdr(listener.accept()?.0, |req: &tungstenite::handshake::server::Request, resp| {
            auth = req.headers().get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or_default().to_string();
            Ok(resp)
        })
        .map_err(|e| anyhow::anyhow!("the stand-in's handshake failed: {e}"))?;
        let mut audio = Vec::new();
        loop {
            match ws.read()? {
                Message::Binary(b) => audio.extend_from_slice(&b),
                Message::Text(t) if t.contains("CloseStream") => break,
                _ => {}
            }
        }
        for m in [result("open serve", false), result("open serve.rs", false), result("Open serve.rs.", true)] {
            ws.send(m)?;
        }
        ws.close(None)?;
        while ws.read().is_ok() {}
        Ok((auth, audio))
    });
    let (to_session, queue) = mpsc::channel();
    let (out, frames) = mpsc::channel();
    // All of it queued before the session has a socket, which is how a short press arrives.
    for m in [LiveIn::Audio(B64.encode([1u8, 2, 3, 4])), LiveIn::Audio(B64.encode([5u8, 6])), LiveIn::Stop] {
        to_session.send(m)?;
    }
    let url = format!("ws://{addr}/client/v4/accounts/abc123/ai/run/{LIVE_MODEL}?encoding=linear16");
    live_session(&url, secret, "a1", &queue, &out).map_err(|f| anyhow::anyhow!("the live session failed: {}", f.detail))?;
    let (auth, audio) = stand_in.join().map_err(|_| anyhow::anyhow!("the stand-in panicked"))??;
    assert_eq!(auth, format!("Bearer {secret}"));
    assert_eq!(audio, [1, 2, 3, 4, 5, 6], "audio queued before the socket opened was lost or reordered");
    let got: Vec<serde_json::Value> = frames.try_iter().map(|f| serde_json::from_str(&f).unwrap_or_default()).collect();
    let want = [
        serde_json::json!({ "t": "speech.live", "id": "a1", "state": "open" }),
        serde_json::json!({ "t": "speech.live", "id": "a1", "words": "open serve", "settled": 0 }),
        serde_json::json!({ "t": "speech.live", "id": "a1", "words": "open serve.rs", "settled": 0 }),
        serde_json::json!({ "t": "speech.live", "id": "a1", "words": "Open serve.rs.", "settled": 2 }),
        serde_json::json!({ "t": "speech.live", "id": "a1", "state": "done", "text": "Open serve.rs." }),
    ];
    assert!(got == want, "the live frames were {got:?}");

    // A refusal is an HTTP answer to the handshake. It must come out as the phone's reason, with
    // the token cut from the detail even if the far side echoes it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let stub = std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let body = format!("{{\"errors\":[{{\"code\":10000,\"message\":\"Authentication error {secret}\"}}]}}");
            let _ = write!(s, "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    let (_to_session, queue) = mpsc::channel();
    match live_session(&format!("ws://{addr}/"), secret, "a2", &queue, &out) {
        Err(f) => {
            assert_eq!(f.reason, "key");
            assert!(f.detail.contains("Authentication error") && !f.detail.contains(secret), "detail: {}", f.detail);
        }
        Ok(()) => panic!("a refused handshake was taken for a session"),
    }
    let _ = stub.join();

    // `wss://` at a port that hangs up: the TLS side is built and used, and failing is a reason
    // the phone has a line for rather than a panic.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let stub = std::thread::spawn(move || drop(listener.accept()));
    assert_eq!(live_session(&format!("wss://{addr}/"), secret, "a3", &queue, &out).err().map(|f| f.reason), Some("offline"));
    let _ = stub.join();
    assert!(frames.try_iter().next().is_none(), "a session that never opened sent the phone a frame");
    Ok(())
}
