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
//! Every provider is an upload after release, so all three fit one shape. Streaming (ElevenLabs'
//! realtime API with single-use tokens) would be a second verb beside `transcribe`, not a change
//! to this one.

// The bridge (`serve.rs`, behind `web`) is the only caller outside the selfcheck.
#![cfg_attr(not(feature = "web"), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::time::Duration;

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
        // So the phone can tell "too old for this" from "not set up" without guessing.
        "version": env!("CARGO_PKG_VERSION"),
        "error": error,
    })
}

/// Why a provider call failed, in the four words the phone has a line for.
pub struct Failure {
    /// `key` (refused the key), `limit` (quota or rate), `offline` (never reached it), `provider`.
    pub reason: &'static str,
    pub detail: String,
}

impl Failure {
    fn new(reason: &'static str, detail: impl Into<String>) -> Failure {
        Failure { reason, detail: detail.into() }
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
