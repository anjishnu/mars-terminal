//! Alerts that reach a phone with Rover closed: Web Push, sent by this machine.
//!
//! A phone that turns alerts on makes a signing key of its own, subscribes with it, and hands each
//! paired machine the subscription and that key (`push.set`). The machine then posts straight to
//! Apple's or Google's push service: no Rover server, no account, and no need of the tunnel. The
//! key is the PHONE's because a subscription accepts one sender key and a phone has several
//! machines. What it can do is limited to putting notices on that one phone.
//!
//! The text is encrypted to the phone (RFC 8291), so the push service carries what it cannot read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use ring::{aead, agreement, digest, hkdf, rand, signature};
use serde::{Deserialize, Serialize};

/// How often every session is asked for its board while some phone wants alerts.
const LOOK_EVERY: Duration = Duration::from_secs(10);
/// A phone says it is on screen every 20 s. Past this it is taken to be in a pocket, because a
/// suspended page cannot say that it left.
const SEEN_FOR: u64 = 45;
/// How long the push service holds a notice for a phone it cannot reach.
const TTL_SECS: &str = "3600";

/// One phone that wants alerts.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Phone {
    pub id: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    /// The phone's own signing key: the private scalar, and the public point.
    pub key: String,
    pub public: String,
    /// Where Rover is served, for the address a tap opens.
    pub app: String,
    /// The push service has given this address up. Kept, so that the phone can be told the next
    /// time it offers the same one, and get another.
    #[serde(default)]
    pub gone: bool,
}

impl Phone {
    /// Read from a `push.set` frame. `None` for anything that could not be sent to, so a bad frame
    /// is refused while the person is looking rather than failing later in silence.
    pub fn from_frame(v: &serde_json::Value) -> Option<Phone> {
        let s = |k: &str| v[k].as_str().map(str::to_string).filter(|x| !x.is_empty() && x.len() < 2048);
        let p = Phone {
            id: s("id")?, endpoint: s("endpoint")?, p256dh: s("p256dh")?, auth: s("auth")?,
            key: s("key")?, public: s("public")?, app: s("app")?, gone: false,
        };
        let sized = |x: &str, n: usize| B64.decode(x).is_ok_and(|b| b.len() == n);
        (push_service(&p.endpoint).is_some()
            && ["https://", "http://localhost:", "http://127.0.0.1:"].iter().any(|o| p.app.starts_with(o))
            && sized(&p.p256dh, 65) && sized(&p.auth, 16) && sized(&p.key, 32) && sized(&p.public, 65))
        .then_some(p)
    }
}

/// The origin of a known push service, or `None`. This machine posts to whatever address it is
/// given, so it is given only these: otherwise a paired client could aim it at the local network.
pub fn push_service(endpoint: &str) -> Option<String> {
    let host = endpoint.strip_prefix("https://")?.split('/').next()?;
    let known = host == "fcm.googleapis.com"
        || host == "updates.push.services.mozilla.com"
        || host.ends_with(".push.apple.com")
        || host.ends_with(".notify.windows.com");
    known.then(|| format!("https://{host}"))
}

// ── who wants alerts ─────────────────────────────────────────────────────────

static STORE: Mutex<()> = Mutex::new(());
/// Phone id → when it last said Rover was on its screen.
static SEEN: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
/// Sessions that gave no board: started by a Mars from before alerts, so nothing in them can raise one.
static BLIND: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn store_path() -> Option<PathBuf> {
    crate::sys::paths::home_dir().map(|h| h.join(".mars").join("push.json"))
}

pub fn load_from(path: &Path) -> Vec<Phone> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Private before it holds anything, then renamed into place, as `speech::save_to` does.
fn save_to(path: &Path, phones: &[Phone]) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, b"")?;
    crate::sys::fsperm::restrict_file(&tmp)?;
    std::fs::write(&tmp, serde_json::to_string_pretty(phones)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Add or replace a phone. Rover sends this on every connection, so an unchanged one writes nothing.
pub fn add_at(path: &Path, p: Phone) -> Result<()> {
    let _g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = load_from(path);
    if all.iter().any(|x| *x == Phone { gone: x.gone, ..p.clone() }) {
        return Ok(());
    }
    all.retain(|x| x.id != p.id);
    all.push(p);
    save_to(path, &all)
}

pub fn remove_at(path: &Path, id: &str) -> Result<()> {
    let _g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = load_from(path);
    let before = all.len();
    all.retain(|x| x.id != id);
    if all.len() == before { Ok(()) } else { save_to(path, &all) }
}

pub fn mark_gone_at(path: &Path, endpoint: &str) -> Result<()> {
    let _g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = load_from(path);
    all.iter_mut().filter(|x| x.endpoint == endpoint).for_each(|x| x.gone = true);
    save_to(path, &all)
}

/// Forget every phone: a rotated pairing token drops them, and an alert is part of being paired.
pub fn forget_all() {
    if let Some(p) = store_path() {
        let _ = std::fs::remove_file(p);
    }
}

pub fn seen(id: &str, on_screen: bool, now: u64) {
    let mut g = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    if on_screen { m.insert(id.to_string(), now); } else { m.remove(id); }
}

pub fn on_screen(id: &str, now: u64) -> bool {
    let g = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().and_then(|m| m.get(id)).is_some_and(|t| now.saturating_sub(*t) < SEEN_FOR)
}

pub fn status_json(id: &str, error: Option<&str>, sent: bool) -> String {
    let phone = store_path().and_then(|p| load_from(&p).into_iter().find(|x| x.id == id));
    let gone = phone.as_ref().is_some_and(|p| p.gone);
    serde_json::json!({
        "t": "push", "on": phone.is_some() && !gone, "gone": gone, "sent": sent, "error": error,
        "blind": *BLIND.lock().unwrap_or_else(|e| e.into_inner()),
    }).to_string()
}

// ── one notice, sealed and sent ──────────────────────────────────────────────

struct Len(usize);
impl hkdf::KeyType for Len {
    fn len(&self) -> usize { self.0 }
}

fn expand(prk: &hkdf::Prk, info: &[&[u8]], n: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; n];
    prk.expand(info, Len(n)).and_then(|o| o.fill(&mut out)).map_err(|_| anyhow!("could not derive a key"))?;
    Ok(out)
}

/// RFC 8291 after the key agreement: the body a push service is posted. Pure, so the RFC's own
/// worked example can check it.
pub fn seal(shared: &[u8], ours: &[u8], theirs: &[u8], auth: &[u8], salt: &[u8; 16], text: &[u8]) -> Result<Vec<u8>> {
    let ikm = expand(
        &hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(shared),
        &[b"WebPush: info\0", theirs, ours], 32,
    )?;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    let cek = expand(&prk, &[b"Content-Encoding: aes128gcm\0"], 16)?;
    let nonce = expand(&prk, &[b"Content-Encoding: nonce\0"], 12)?;
    let bad = |_| anyhow!("could not encrypt");
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).map_err(bad)?);
    let mut sealed = text.to_vec();
    sealed.push(2); // the last (and only) record
    key.seal_in_place_append_tag(
        aead::Nonce::try_assume_unique_for_key(&nonce).map_err(bad)?, aead::Aad::empty(), &mut sealed,
    ).map_err(bad)?;
    let mut out = salt.to_vec();
    out.extend_from_slice(&4096u32.to_be_bytes());
    out.push(ours.len() as u8);
    out.extend_from_slice(ours);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// The phone's key vouching for this request, to this push service, for twelve hours.
pub fn vouch(p: &Phone, now: u64) -> Result<String> {
    let aud = push_service(&p.endpoint).ok_or_else(|| anyhow!("not a push service"))?;
    let claims = serde_json::json!({ "aud": aud, "exp": now + 12 * 3600, "sub": "https://mars-terminal.com" });
    let head = format!("{}.{}", B64.encode(r#"{"typ":"JWT","alg":"ES256"}"#), B64.encode(claims.to_string()));
    let rng = rand::SystemRandom::new();
    let key = signature::EcdsaKeyPair::from_private_key_and_public_key(
        &signature::ECDSA_P256_SHA256_FIXED_SIGNING, &B64.decode(&p.key)?, &B64.decode(&p.public)?, &rng,
    ).map_err(|_| anyhow!("the phone's key does not hold together"))?;
    let sig = key.sign(&rng, head.as_bytes()).map_err(|_| anyhow!("could not sign"))?;
    Ok(format!("vapid t={head}.{}, k={}", B64.encode(sig.as_ref()), p.public))
}

/// What the phone is told. The shape is Declarative Web Push: iOS 18.4 and later shows it with no
/// help from Rover's code, and Rover's service worker reads the same fields everywhere else.
pub fn message(p: &Phone, on: &str, frame: &serde_json::Value) -> serde_json::Value {
    let text = |k: &str, n: usize| frame[k].as_str().unwrap_or("").chars().take(n).collect::<String>();
    let body = match text("stakes", 120) {
        s if s.is_empty() => text("body", 400),
        s => format!("{}\n{s}", text("body", 400)),
    };
    // The same identity Rover gives a notice it raises itself, so the two replace each other.
    let machine = on.split('-').next().unwrap_or(on);
    let pane = frame["paneId"].as_str().unwrap_or("");
    let navigate = if pane.is_empty() { format!("{}/rover", p.app) } else { format!("{}/rover#pane={pane}&on={on}", p.app) };
    serde_json::json!({
        "web_push": 8030,
        "notification": {
            "title": text("title", 120), "body": body, "navigate": navigate,
            "tag": format!("{machine}/{}", frame["key"].as_str().unwrap_or("")),
            "data": { "paneId": pane, "on": on },
        }
    })
}

pub enum Sent { Yes, Gone, Refused(String), Unreachable(String) }

pub fn send(p: &Phone, msg: &serde_json::Value, now: u64) -> Result<Sent> {
    let rng = rand::SystemRandom::new();
    let mine = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).map_err(|_| anyhow!("no randomness"))?;
    let ours = mine.compute_public_key().map_err(|_| anyhow!("no public key"))?;
    let theirs = B64.decode(&p.p256dh)?;
    let auth = B64.decode(&p.auth)?;
    let mut salt = [0u8; 16];
    rand::SecureRandom::fill(&rng, &mut salt).map_err(|_| anyhow!("no randomness"))?;
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, theirs.clone());
    let body = agreement::agree_ephemeral(mine, &peer, |shared| {
        seal(shared, ours.as_ref(), &theirs, &auth, &salt, msg.to_string().as_bytes())
    }).map_err(|_| anyhow!("the phone's address does not hold together"))??;
    // A newer notice about the same thing replaces one the phone has not received yet.
    let tag = msg["notification"]["tag"].as_str().unwrap_or("");
    let topic = B64.encode(&digest::digest(&digest::SHA256, tag.as_bytes()).as_ref()[..18]);
    Ok(match ureq::post(&p.endpoint)
        .timeout(Duration::from_secs(10))
        .set("Authorization", &vouch(p, now)?)
        .set("Content-Encoding", "aes128gcm")
        .set("Content-Type", "application/octet-stream")
        .set("TTL", TTL_SECS)
        .set("Urgency", "high")
        .set("Topic", &topic)
        .send_bytes(&body)
    {
        Ok(_) => Sent::Yes,
        Err(ureq::Error::Status(404 | 410, _)) => Sent::Gone,
        Err(ureq::Error::Status(code, r)) => {
            let why: String = r.into_string().unwrap_or_default().chars().take(160).collect();
            Sent::Refused(format!("the push service answered {code}: {why}"))
        }
        Err(e) => Sent::Unreachable(e.to_string()),
    })
}

/// Send, and act on the answer. An address the push service has given up is not posted to again.
pub fn deliver(p: &Phone, msg: &serde_json::Value, now: u64) -> std::result::Result<(), (bool, String)> {
    match send(p, msg, now) {
        Ok(Sent::Yes) => Ok(()),
        Ok(Sent::Gone) => {
            if let Some(path) = store_path() {
                let _ = mark_gone_at(&path, &p.endpoint);
            }
            // Worth another try: the phone will bring a new address, and has still not been told.
            Err((true, "this phone's push address has expired".into()))
        }
        Ok(Sent::Refused(why)) => Err((false, why)),
        Ok(Sent::Unreachable(why)) => Err((true, why)),
        Err(e) => Err((false, e.to_string())),
    }
}

pub fn test_message(p: &Phone) -> serde_json::Value {
    message(p, &crate::session::machine_id(), &serde_json::json!({
        "key": "test", "title": "Rover alerts work",
        "body": "This machine can reach your phone with Rover closed.",
    }))
}

// ── the watch ────────────────────────────────────────────────────────────────

/// Look at every session for as long as the bridge runs, whether or not a phone is connected: the
/// rules used to run only inside a phone's own connection, which is the one time nobody needs them.
///
/// The rules are applied PER PHONE. "You are already looking" is a fact about one phone, and a
/// desk tab left open at home must not silence the one in your pocket.
pub fn watch() {
    let mut told: HashMap<String, HashMap<String, u64>> = HashMap::new();
    loop {
        std::thread::sleep(LOOK_EVERY);
        let mut phones = store_path().map(|p| load_from(&p)).unwrap_or_default();
        phones.retain(|p| !p.gone);
        if phones.is_empty() {
            continue;
        }
        let tuning = crate::tuning::load();
        let mut blind = Vec::new();
        for (name, sock) in crate::session::live_sockets() {
            let Some(board) = crate::session::board_once(&sock) else {
                blind.push(name);
                continue;
            };
            let on = crate::session::daemon_fingerprint(&name);
            for p in &phones {
                let now = crate::worklog::now_secs();
                let sent = told.entry(p.id.clone()).or_default();
                let looking = on_screen(&p.id, now);
                let Some(frame) = crate::serve::notify_frame_from_board(&board, looking, sent, now, &tuning) else { continue };
                let Ok(frame) = serde_json::from_str::<serde_json::Value>(&frame) else { continue };
                if let Err((again, why)) = deliver(p, &message(p, &on, &frame), now) {
                    crate::session::debug_log(&format!("[push] not delivered: {why}"));
                    // No network, or an address about to be replaced, is worth another try.
                    if again {
                        if let Some(k) = frame["key"].as_str() {
                            sent.remove(k);
                        }
                    }
                }
            }
        }
        *BLIND.lock().unwrap_or_else(|e| e.into_inner()) = blind;
    }
}
