//! The encrypted channel between Theames and its Teams extension (the extension's side is
//! `ext/background.js`, where the protocol is described).
//!
//! Plain HTTP on 127.0.0.1 carries it, but every request and reply is AES-256-GCM encrypted with a
//! per-session key that only Theames and the paired extension can derive (ECDH P-256 between
//! Theames' key, kept in the encrypted trust store, and the extension's non-extractable key, plus
//! nonces from both sides). Requests carry a sequence number that must go up, so recorded traffic
//! can't be replayed. A request that isn't from the extension's own origin, or not addressed to
//! 127.0.0.1:<port>, is refused before anything else.
//!
//! Pairing: Theames writes a one-time token into the extension (`pair.json`) when it starts. The
//! extension proves it read it (HMAC of its public key) and Theames records that key. The token is
//! deleted as soon as a paired extension checks in.

use aes_gcm::aead::{Aead, KeyInit, OsRng, Payload};
use aes_gcm::{AeadCore, Aes256Gcm, Nonce};
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use aes_gcm::aead::rand_core::RngCore;
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::bridge::{self, Reinject, Shared};
use crate::extension;

const INFO: &[u8] = b"theames-channel-v1";
const MAX_BODY: usize = 256 * 1024;
const MAX_SESSIONS: usize = 64;

struct Session {
    cipher: Aes256Gcm,
    /// Highest sequence number seen, and which of the WINDOW below it were seen too: requests may
    /// arrive out of order (the worker sends several at once), but none is accepted twice.
    max_seq: u64,
    seen: std::collections::HashSet<u64>,
    used: Instant,
}

const WINDOW: u64 = 256;

impl Session {
    /// Accept `seq` once: new, and not older than the window.
    fn accept(&mut self, seq: u64) -> bool {
        if seq == 0 || seq + WINDOW <= self.max_seq || self.seen.contains(&seq) {
            return false;
        }
        self.seen.insert(seq);
        if seq > self.max_seq {
            self.max_seq = seq;
            let floor = self.max_seq.saturating_sub(WINDOW);
            self.seen.retain(|s| *s > floor);
        }
        true
    }
}

pub struct Channel {
    pub port: u16,
    origin: String,
    secret: SecretKey,
    server_pub_b64: String,
    token: Mutex<Option<[u8; 32]>>,
    sessions: Mutex<HashMap<String, Session>>,
    /// Changes whenever the theme changed; pages re-apply when they see a new value. It starts at
    /// this process's start time (ms), so pages also re-apply after Theames restarts (an update,
    /// or settings changed while it was stopped), not only on changes within one run.
    version: AtomicU64,
    uninstalling: AtomicBool,
    /// Unix seconds of the last message from the paired extension.
    last_contact: AtomicU64,
    shared: Arc<Shared>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Bind the channel, (re)write the extension with its address and a fresh pairing token, and serve.
pub async fn start(shared: Arc<Shared>) -> Result<Arc<Channel>> {
    let secret = SecretKey::from_slice(&crate::trust::channel_key()?).context("channel key")?;
    let server_pub_b64 = B64.encode(secret.public_key().to_encoded_point(false).as_bytes());
    let wanted = shared.config.lock().await.channel_port;
    let listener = match TcpListener::bind(("127.0.0.1", wanted)).await {
        Ok(l) if wanted != 0 => l,
        _ => TcpListener::bind(("127.0.0.1", 0)).await.context("opening the extension channel")?,
    };
    let port = listener.local_addr()?.port();
    if port != wanted {
        let mut cfg = shared.config.lock().await;
        cfg.channel_port = port;
        cfg.save().ok();
    }
    let mut token = [0u8; 32];
    OsRng.fill_bytes(&mut token);
    extension::write(port, &server_pub_b64, Some(&B64.encode(token)))?;
    let dir = extension::dir();
    let chan = Arc::new(Channel {
        port,
        origin: format!("chrome-extension://{}", extension::id(&dir)),
        secret,
        server_pub_b64,
        token: Mutex::new(Some(token)),
        sessions: Mutex::new(HashMap::new()),
        version: AtomicU64::new(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(1)),
        uninstalling: AtomicBool::new(false),
        last_contact: AtomicU64::new(0),
        shared: shared.clone(),
    });
    println!("[theames] extension channel on 127.0.0.1:{port} for {}", chan.origin);

    // theme files changed under the pages (an update): every page re-applies
    tokio::spawn({
        let c = chan.clone();
        async move {
            loop {
                c.shared.reapply.notified().await;
                c.version.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    tokio::spawn({
        let c = chan.clone();
        async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let c = c.clone();
                        tokio::spawn(async move {
                            if let Err(e) = c.serve(stream).await {
                                eprintln!("[theames] channel: {e:#}");
                            }
                        });
                    }
                    Err(e) => {
                        eprintln!("[theames] channel accept: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
    });
    Ok(chan)
}

impl Channel {
    /// Has the paired extension been in touch in the last `secs` seconds?
    pub fn heard_from_within(&self, secs: u64) -> bool {
        now().saturating_sub(self.last_contact.load(Ordering::SeqCst)) <= secs
    }

    async fn serve(self: &Arc<Self>, stream: TcpStream) -> Result<()> {
        let mut r = BufReader::new(stream);
        let mut line = String::new();
        r.read_line(&mut line).await?;
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or("").to_string());
        let (mut len, mut host, mut origin) = (0usize, String::new(), String::new());
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).await? == 0 || h == "\r\n" || h == "\n" {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let v = v.trim().to_string();
                match k.trim().to_ascii_lowercase().as_str() {
                    "content-length" => len = v.parse().unwrap_or(0),
                    "host" => host = v,
                    "origin" => origin = v,
                    _ => {}
                }
            }
        }
        let (status, body) = if host != format!("127.0.0.1:{}", self.port) || origin != self.origin {
            (403, json!({ "error": "not the Theames extension" }))
        } else if method != "POST" || len > MAX_BODY {
            (405, json!({ "error": "bad request" }))
        } else {
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).await?;
            match serde_json::from_slice::<Value>(&buf) {
                Ok(req) => self.route(&path, req).await,
                Err(_) => (400, json!({ "error": "bad json" })),
            }
        };
        let text = body.to_string();
        let reason = match status { 200 => "OK", 401 => "Unauthorized", 403 => "Forbidden", 409 => "Conflict", _ => "Bad Request" };
        let head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", text.len());
        let mut s = r.into_inner();
        s.write_all(head.as_bytes()).await?;
        s.write_all(text.as_bytes()).await?;
        s.shutdown().await.ok();
        Ok(())
    }

    async fn route(self: &Arc<Self>, path: &str, req: Value) -> (u16, Value) {
        let res = match path {
            "/pair" => self.pair(&req).await,
            "/hello" => self.hello(&req).await,
            "/rpc" => self.rpc(&req).await,
            _ => Err((404, anyhow!("no such endpoint"))),
        };
        match res {
            Ok(v) => (200, v),
            Err((code, e)) => {
                if code != 401 {
                    eprintln!("[theames] channel {path}: {e:#}");
                }
                (code, json!({ "error": e.to_string() }))
            }
        }
    }

    fn cipher_for(&self, peer: &[u8], salt: &[u8]) -> Result<Aes256Gcm> {
        let pk = PublicKey::from_sec1_bytes(peer).map_err(|_| anyhow!("bad public key"))?;
        let shared = p256::ecdh::diffie_hellman(self.secret.to_nonzero_scalar(), pk.as_affine());
        let mut okm = [0u8; 32];
        Hkdf::<Sha256>::new(Some(salt), shared.raw_secret_bytes()).expand(INFO, &mut okm).map_err(|_| anyhow!("hkdf"))?;
        Aes256Gcm::new_from_slice(&okm).map_err(|_| anyhow!("key"))
    }

    async fn pair(&self, req: &Value) -> Result<Value, (u16, anyhow::Error)> {
        let bad = |m: &str| (400u16, anyhow!(m.to_string()));
        let pubk = b64(&req["pub"]).ok_or_else(|| bad("missing pub"))?;
        let mac = b64(&req["mac"]).ok_or_else(|| bad("missing mac"))?;
        PublicKey::from_sec1_bytes(&pubk).map_err(|_| bad("bad public key"))?;
        let mut token = self.token.lock().await;
        let Some(t) = *token else { return Err((401, anyhow!("pairing is closed; restart Theames to pair again"))) };
        let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&t).map_err(|_| bad("hmac"))?;
        m.update(&pubk);
        m.verify_slice(&mac).map_err(|_| (401, anyhow!("wrong pairing token")))?;
        crate::trust::set_ext_pub(&pubk).map_err(|e| (500, e))?;
        *token = None;
        extension::write_pair(self.port, &self.server_pub_b64, None).map_err(|e| (500, e))?;
        println!("[theames] the Theames extension paired");
        Ok(json!({ "ok": true }))
    }

    async fn hello(&self, req: &Value) -> Result<Value, (u16, anyhow::Error)> {
        let pubk = b64(&req["pub"]).ok_or((400, anyhow!("missing pub")))?;
        let cn = b64(&req["cn"]).filter(|c| c.len() == 16).ok_or((400, anyhow!("bad cn")))?;
        if crate::trust::ext_pub().as_deref() != Some(&pubk[..]) {
            return Err((401, anyhow!("not paired")));
        }
        let mut sn = [0u8; 16];
        OsRng.fill_bytes(&mut sn);
        let mut sid_raw = [0u8; 16];
        OsRng.fill_bytes(&mut sid_raw);
        let sid: String = sid_raw.iter().map(|b| format!("{b:02x}")).collect();
        let cipher = self.cipher_for(&pubk, &[&cn[..], &sn[..]].concat()).map_err(|e| (400, e))?;
        let iv = Aes256Gcm::generate_nonce(&mut OsRng);
        let proof = cipher.encrypt(&iv, Payload { msg: b"theames-hello", aad: &cn }).map_err(|_| (500, anyhow!("encrypt")))?;
        {
            let mut ss = self.sessions.lock().await;
            ss.retain(|_, s| s.used.elapsed() < Duration::from_secs(3600));
            while ss.len() >= MAX_SESSIONS {
                let oldest = ss.iter().min_by_key(|(_, s)| s.used).map(|(k, _)| k.clone()).unwrap();
                ss.remove(&oldest);
            }
            ss.insert(sid.clone(), Session { cipher, max_seq: 0, seen: Default::default(), used: Instant::now() });
        }
        // the paired extension is here: nobody else gets to pair this run
        let mut token = self.token.lock().await;
        if token.take().is_some() {
            extension::write_pair(self.port, &self.server_pub_b64, None).map_err(|e| (500, e))?;
        }
        Ok(json!({ "sid": sid, "sn": B64.encode(sn), "iv": B64.encode(iv), "proof": B64.encode(proof) }))
    }

    async fn rpc(self: &Arc<Self>, req: &Value) -> Result<Value, (u16, anyhow::Error)> {
        let sid = req["sid"].as_str().ok_or((400, anyhow!("missing sid")))?.to_string();
        let iv = b64(&req["iv"]).filter(|v| v.len() == 12).ok_or((400, anyhow!("bad iv")))?;
        let ct = b64(&req["ct"]).ok_or((400, anyhow!("missing ct")))?;
        let msg: Value = {
            let mut ss = self.sessions.lock().await;
            let s = ss.get_mut(&sid).ok_or((401, anyhow!("no such session")))?;
            let aad = format!("{sid}|req");
            let plain = s.cipher.decrypt(Nonce::from_slice(&iv), Payload { msg: &ct, aad: aad.as_bytes() })
                .map_err(|_| (400, anyhow!("can't decrypt")))?;
            let msg: Value = serde_json::from_slice(&plain).map_err(|_| (400, anyhow!("bad message")))?;
            let seq = msg["seq"].as_u64().ok_or((400, anyhow!("missing seq")))?;
            if !s.accept(seq) {
                return Err((409, anyhow!("replayed request")));
            }
            s.used = Instant::now();
            msg
        };
        self.last_contact.store(now(), Ordering::SeqCst);
        let seq = msg["seq"].as_u64().unwrap_or(0);
        let action = msg["action"].as_str().unwrap_or("").to_string();
        let reply = self.handle(&action, msg["payload"].clone()).await;
        let mut out = match reply {
            Ok((data, apply)) => json!({ "ok": true, "data": data, "apply": apply }),
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
        out["seq"] = json!(seq);
        let ss = self.sessions.lock().await;
        let s = ss.get(&sid).ok_or((401, anyhow!("session ended")))?;
        let iv = Aes256Gcm::generate_nonce(&mut OsRng);
        let aad = format!("{sid}|res");
        let ct = s.cipher.encrypt(&iv, Payload { msg: out.to_string().as_bytes(), aad: aad.as_bytes() })
            .map_err(|_| (500, anyhow!("encrypt")))?;
        Ok(json!({ "iv": B64.encode(iv), "ct": B64.encode(ct) }))
    }

    /// One request from a page. Returns (data, whether that page should re-apply at once).
    async fn handle(self: &Arc<Self>, action: &str, payload: Value) -> Result<(Value, bool)> {
        match action {
            "__events" => {
                return Ok((json!({ "version": self.version.load(Ordering::SeqCst), "uninstall": self.uninstalling.load(Ordering::SeqCst) }), false));
            }
            "__ready" => {
                crate::maybe_welcome().await;
                return Ok((json!({ "ok": true }), false));
            }
            _ => {}
        }
        if self.uninstalling.load(Ordering::SeqCst) {
            bail!("Theames is being uninstalled");
        }
        let (mut data, reinject) = bridge::handle(&self.shared, action, payload).await?;
        if action == "getTheme" {
            mods_as_files(&mut data)?;
        }
        Ok(match reinject {
            Reinject::None => (data, false),
            Reinject::Apply => {
                self.version.fetch_add(1, Ordering::SeqCst);
                (data, true)
            }
            Reinject::Uninstall => {
                self.uninstalling.store(true, Ordering::SeqCst);
                // let every page see the uninstall (they poll every few seconds) before going
                tokio::spawn(async {
                    tokio::time::sleep(Duration::from_secs(8)).await;
                    crate::uninstall_now().await;
                });
                (data, false)
            }
        })
    }
}

/// Replace each mod's source with an extension file the browser injects (see `extension`).
fn mods_as_files(theme: &mut Value) -> Result<()> {
    let mut keep = Vec::new();
    if let Some(mods) = theme["mods"].as_array_mut() {
        for m in mods.iter_mut() {
            let name = m["name"].as_str().unwrap_or("").to_string();
            let source = m["source"].as_str().unwrap_or("").to_string();
            let (file, hash) = extension::write_mod(&name, &source)?;
            *m = json!({ "name": name, "source": format!("sha:{hash}"), "file": file });
            keep.push(file);
        }
    }
    extension::prune_mods(&keep);
    Ok(())
}

fn b64(v: &Value) -> Option<Vec<u8>> {
    v.as_str().and_then(|s| B64.decode(s).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_window() {
        let key = Aes256Gcm::new_from_slice(&[7u8; 32]).unwrap();
        let mut s = Session { cipher: key, max_seq: 0, seen: Default::default(), used: Instant::now() };
        assert!(s.accept(2) && s.accept(1) && s.accept(3), "out of order is fine");
        assert!(!s.accept(2) && !s.accept(3), "the same one twice is not");
        assert!(!s.accept(0));
        assert!(s.accept(1000));
        assert!(!s.accept(500), "older than the window");
        assert!(s.accept(999) && !s.accept(999));
    }
}
