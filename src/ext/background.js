// Theames extension service worker: the only thing that talks to Theames itself.
//
// Channel (Theames <-> this worker), over http://127.0.0.1:<port> but end-to-end encrypted:
//  - This worker has a P-256 key pair made here, private key NON-extractable, kept in IndexedDB.
//  - Theames' public key and port are in pair.json, which Theames writes into this extension.
//  - Pairing (once): POST /pair { pub, mac } where mac = HMAC-SHA256(one-time token from pair.json, pub).
//  - Each session: POST /hello { pub, cn } -> { sid, sn, iv, proof }. Both sides derive
//      key = HKDF-SHA256(ECDH(their private, other public), salt = cn || sn, info = "theames-channel-v1")
//    and the worker checks `proof` decrypts to "theames-hello" (only Theames' private key gives that key).
//  - Requests: POST /rpc { sid, iv, ct } with AES-256-GCM(key, { seq, action, payload }, aad = sid|req);
//    replies come back the same way (aad = sid|res). seq only goes up, so nothing can be replayed.
// Pages reach this worker through chrome.runtime.sendMessage (externally_connectable: Teams only).
"use strict";

const TEAMS = "https://teams.microsoft.com";
const enc = new TextEncoder(), dec = new TextDecoder();
const b64 = (buf) => btoa(String.fromCharCode(...new Uint8Array(buf)));
const unb64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const rand = (n) => crypto.getRandomValues(new Uint8Array(n));
const concat = (a, b) => { const o = new Uint8Array(a.length + b.length); o.set(a); o.set(b, a.length); return o; };

function idb() {
  return new Promise((res, rej) => {
    const r = indexedDB.open("theames", 1);
    r.onupgradeneeded = () => r.result.createObjectStore("keys");
    r.onsuccess = () => res(r.result);
    r.onerror = () => rej(r.error);
  });
}
async function idbGet(k) { const db = await idb(); return new Promise((res) => { const q = db.transaction("keys").objectStore("keys").get(k); q.onsuccess = () => res(q.result); q.onerror = () => res(undefined); }); }
async function idbPut(k, v) { const db = await idb(); return new Promise((res, rej) => { const t = db.transaction("keys", "readwrite"); t.objectStore("keys").put(v, k); t.oncomplete = res; t.onerror = () => rej(t.error); }); }

let keysP = null;
function myKeys() {
  return keysP || (keysP = (async () => {
    let k = await idbGet("ecdh");
    if (!k) {
      const pair = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, false, ["deriveBits"]);
      k = { priv: pair.privateKey, pub: b64(await crypto.subtle.exportKey("raw", pair.publicKey)) };
      await idbPut("ecdh", k);
    }
    return k;
  })());
}

async function pairInfo() {
  const r = await fetch(chrome.runtime.getURL("pair.json"), { cache: "no-store" });
  return r.json();
}

async function post(port, path, body) {
  const r = await fetch(`http://127.0.0.1:${port}${path}`, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });
  const data = await r.json().catch(() => ({}));
  if (!r.ok) { const e = new Error(data.error || ("HTTP " + r.status)); e.status = r.status; throw e; }
  return data;
}

async function sessionKey(serverPubB64, cn, sn) {
  const { priv } = await myKeys();
  const serverPub = await crypto.subtle.importKey("raw", unb64(serverPubB64), { name: "ECDH", namedCurve: "P-256" }, false, []);
  const bits = await crypto.subtle.deriveBits({ name: "ECDH", public: serverPub }, priv, 256);
  const ikm = await crypto.subtle.importKey("raw", bits, "HKDF", false, ["deriveKey"]);
  return crypto.subtle.deriveKey({ name: "HKDF", hash: "SHA-256", salt: concat(cn, sn), info: enc.encode("theames-channel-v1") },
    ikm, { name: "AES-GCM", length: 256 }, false, ["encrypt", "decrypt"]);
}

let session = null, connecting = null;

async function pair(info) {
  if (!info.token) throw new Error("not paired with Theames, and no pairing token (restart Theames)");
  const { pub } = await myKeys();
  const mk = await crypto.subtle.importKey("raw", unb64(info.token), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const mac = b64(await crypto.subtle.sign("HMAC", mk, unb64(pub)));
  await post(info.port, "/pair", { pub, mac });
}

async function hello(info) {
  const { pub } = await myKeys();
  const cn = rand(16);
  const h = await post(info.port, "/hello", { pub, cn: b64(cn) });
  const key = await sessionKey(info.server, cn, unb64(h.sn));
  const proof = await crypto.subtle.decrypt({ name: "AES-GCM", iv: unb64(h.iv), additionalData: cn }, key, unb64(h.proof))
    .catch(() => { throw new Error("Theames' reply didn't prove its key; not talking to it"); });
  if (dec.decode(proof) !== "theames-hello") throw new Error("bad hello proof");
  return { port: info.port, sid: h.sid, key, seq: 0 };
}

function connect() {
  return connecting || (connecting = (async () => {
    try {
      const info = await pairInfo();
      try { session = await hello(info); }
      catch (e) {
        if (e.status !== 401) throw e;
        await pair(info);              // unknown to Theames: pair with the one-time token, then retry
        session = await hello(info);
      }
      return session;
    } finally { connecting = null; }
  })());
}

async function rpc(action, payload, retried) {
  const s = session || await connect();
  const seq = ++s.seq;
  const iv = rand(12);
  const ct = await crypto.subtle.encrypt({ name: "AES-GCM", iv, additionalData: enc.encode(s.sid + "|req") }, s.key,
    enc.encode(JSON.stringify({ seq, action, payload: payload ?? null })));
  let r;
  try { r = await post(s.port, "/rpc", { sid: s.sid, iv: b64(iv), ct: b64(ct) }); }
  catch (e) {
    if (session === s) session = null;  // Theames restarted / session expired: new handshake once
    if (!retried) return rpc(action, payload, true);
    throw e;
  }
  const plain = await crypto.subtle.decrypt({ name: "AES-GCM", iv: unb64(r.iv), additionalData: enc.encode(s.sid + "|res") }, s.key, unb64(r.ct));
  const msg = JSON.parse(dec.decode(plain));
  if (msg.seq !== seq) throw new Error("reply out of order");
  return msg;
}

// Mods are files in this extension; the browser injects them, so Teams' page CSP doesn't apply and
// no code is ever made from strings. Each file calls window.__theamesRunMod(...) (bootstrap.js),
// which only runs it in pages that want that exact version. A file is only injected while its
// contents still match the SHA-256 in its name (mods/<sha256>.js): one changed on disk by anything
// other than Theames is skipped (and Theames puts it back).
async function intact(file) {
  try {
    const want = /^mods\/([0-9a-f]{64})\.js$/.exec(file)[1];
    const r = await fetch(chrome.runtime.getURL(file), { cache: "no-store" });
    const got = [...new Uint8Array(await crypto.subtle.digest("SHA-256", await r.arrayBuffer()))].map((b) => b.toString(16).padStart(2, "0")).join("");
    if (got !== want) console.error("[theames] " + file + " doesn't match its hash; not injecting it");
    return got === want;
  } catch { return false; }
}
let injecting = Promise.resolve();
function loadMods(wanted) {
  injecting = injecting.then(async () => {
    const files = [];
    for (const f of wanted) if (await intact(f)) files.push(f);
    if (!files.length) return;
    const tabs = await chrome.tabs.query({ url: TEAMS + "/*" });
    for (const t of tabs) {
      try { await chrome.scripting.executeScript({ target: { tabId: t.id }, world: "MAIN", files }); }
      catch (e) { /* a page that is going away */ }
    }
  });
  return injecting;
}

chrome.runtime.onMessageExternal.addListener((msg, sender, reply) => {
  if (sender.origin !== TEAMS || !msg || typeof msg.kind !== "string") return;
  (async () => {
    try {
      if (msg.kind === "req") {
        const r = await rpc(String(msg.action), msg.payload);
        reply({ ok: r.ok, data: r.data, error: r.error, apply: !!r.apply });
      } else if (msg.kind === "events") {
        const r = await rpc("__events", null);
        reply({ ok: true, data: r.data });
      } else if (msg.kind === "loadMods") {
        const files = (msg.files || []).filter((f) => /^mods\/[0-9a-f]{64}\.js$/.test(f));
        await loadMods(files);
        reply({ ok: true });
      } else reply({ ok: false, error: "unknown" });
    } catch (e) { reply({ ok: false, error: String(e.message || e) }); }
  })();
  return true;
});
