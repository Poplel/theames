//! The Theames browser extension that Teams loads instead of opening a debug port.
//!
//! Theames writes the extension's files itself, every start: a manifest, `shim.js` +
//! `bootstrap.js` (content scripts in every Teams page), the service worker that holds the
//! encrypted channel to Theames (see `channel`), and `pair.json` (the channel's port, Theames'
//! public key and, until the extension has checked in, a one-time pairing token). Mods are written
//! as separate files under `mods/` and injected by the browser on request, never evaluated from
//! strings (Teams' CSP forbids that, and it keeps code off the channel).
//!
//! Teams is started with `--embedded-browser-webview-enable-extension --load-extension=<dir>`
//! (through `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS`). On macOS the folder has to be inside Teams'
//! sandbox container, or its WebView can't read it.

use anyhow::{Context, Result};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const SHIM: &str = include_str!("ext/shim.js");
const BACKGROUND: &str = include_str!("ext/background.js");
const BOOTSTRAP: &str = include_str!("bootstrap.js");

/// Where the extension lives.
pub fn dir() -> PathBuf {
    let name = match std::env::var_os("THEAMES_HOME") {
        // a test data folder gets its own extension (and so its own extension id)
        Some(h) => format!("theames-ext-{}", &crate::trust::sha256_hex(h.to_string_lossy().as_bytes())[..8]),
        None => "theames-ext".into(),
    };
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir().unwrap_or_default().join("Library/Containers/com.microsoft.teams2/Data").join(name)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = &name;
        crate::config::base_dir().join("ext")
    }
}

/// The id Chromium gives an unpacked extension: from the SHA-256 of its folder's path.
pub fn id(dir: &Path) -> String {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut p = dir.to_string_lossy().into_owned();
    // Chromium normalises a Windows drive letter to upper case before hashing
    #[cfg(windows)]
    if p.as_bytes().get(1) == Some(&b':') {
        p = p[..1].to_ascii_uppercase() + &p[1..];
    }
    let hex = crate::trust::sha256_hex(p.as_bytes());
    hex[..32].chars().map(|c| (b'a' + c.to_digit(16).unwrap() as u8) as char).collect()
}

/// The WebView2 browser arguments Teams starts with: the extension, and nothing else.
pub fn browser_args() -> String {
    let d = dir().to_string_lossy().into_owned();
    let d = if d.contains(' ') { format!("\"{d}\"") } else { d };
    format!("--embedded-browser-webview-enable-extension --load-extension={d}")
}

/// Every file Theames put in the extension folder, with its exact bytes (path inside the folder ->
/// contents). `repair` puts back anything that differs and removes anything else.
static EXPECTED: std::sync::Mutex<BTreeMap<String, Vec<u8>>> = std::sync::Mutex::new(BTreeMap::new());

/// Write a file and record it, under the lock `repair` holds too, so a check never sees a file
/// Theames is still writing as someone else's.
fn expect(rel: &str, data: &[u8]) -> Result<()> {
    let mut exp = EXPECTED.lock().unwrap();
    exp.insert(rel.to_string(), data.to_vec());
    write_file(&dir().join(rel), data)
}

/// Write the extension's files (everything but `mods/`, which `write_mod` fills on demand).
pub fn write(port: u16, server_pub_b64: &str, token_b64: Option<&str>) -> Result<()> {
    let dir = dir();
    std::fs::create_dir_all(dir.join("mods")).with_context(|| format!("creating {}", dir.display()))?;
    let version = env!("CARGO_PKG_VERSION");
    // the service worker's file name changes with each build: WebView2 keeps running a cached
    // worker for an unchanged name, even when the file and version changed
    let build = &crate::trust::sha256_hex(BACKGROUND.as_bytes())[..10];
    let worker = format!("background-{build}.js");
    let teams = "https://teams.microsoft.com/*";
    let manifest = json!({
        "manifest_version": 3,
        "name": "Theames",
        "version": version,
        "description": "Themes and mods for Microsoft Teams. Managed by the Theames app; don't edit.",
        "background": { "service_worker": worker },
        "permissions": ["scripting"],
        "host_permissions": [teams, "http://127.0.0.1/*"],
        "externally_connectable": { "matches": [teams] },
        "content_scripts": [{
            "matches": [teams], "js": ["shim.js", "bootstrap.js"], "world": "MAIN",
            "run_at": "document_start", "all_frames": false, "match_origin_as_fallback": true
        }]
    });
    EXPECTED.lock().unwrap().clear();
    expect("manifest.json", serde_json::to_string_pretty(&manifest)?.as_bytes())?;
    expect("shim.js", SHIM.replace("__EXT_ID__", &id(&dir)).as_bytes())?;
    expect("bootstrap.js", BOOTSTRAP.as_bytes())?;
    expect(&worker, BACKGROUND.as_bytes())?;
    write_pair(port, server_pub_b64, token_b64)?;
    repair(); // and nothing else: files left over from earlier versions, or put there by anything else
    Ok(())
}

/// `pair.json`: how the extension finds and checks Theames (and, while unpaired, the token).
pub fn write_pair(port: u16, server_pub_b64: &str, token_b64: Option<&str>) -> Result<()> {
    let mut pair = json!({ "port": port, "server": server_pub_b64 });
    if let Some(t) = token_b64 {
        pair["token"] = json!(t);
    }
    expect("pair.json", serde_json::to_string(&pair)?.as_bytes())
}

/// Write one mod's code as an extension file the browser can inject: `mods/<sha256 of the file>.js`.
/// The extension only injects a file whose contents still match the hash in its name. Returns
/// (file, hash of the mod's source - what the page uses to tell versions apart).
pub fn write_mod(name: &str, source: &str) -> Result<(String, String)> {
    let hash = crate::trust::sha256_hex(source.as_bytes());
    let body = format!(
        "window.__theamesRunMod && window.__theamesRunMod({}, {}, function () {{\n{}\n}});\n",
        serde_json::to_string(name)?,
        serde_json::to_string(&hash)?,
        source
    );
    let rel = format!("mods/{}.js", crate::trust::sha256_hex(body.as_bytes()));
    expect(&rel, body.as_bytes())?;
    Ok((rel, hash))
}

/// Forget (and delete) mod files nothing refers to any more.
pub fn prune_mods(keep: &[String]) {
    EXPECTED.lock().unwrap().retain(|rel, _| !rel.starts_with("mods/") || keep.contains(rel));
    repair();
}

/// Put the extension folder back exactly as Theames wrote it: changed files are rewritten, missing
/// ones restored, anything else removed. Returns what was wrong, if anything: something other
/// than Theames changed the extension (a script Teams may already have loaded).
pub fn repair() -> Vec<String> {
    let dir = dir();
    let expected = EXPECTED.lock().unwrap();
    let mut fixed = Vec::new();
    for (rel, data) in expected.iter() {
        let path = dir.join(rel);
        if std::fs::read(&path).ok().as_deref() != Some(&data[..]) && write_file(&path, data).is_ok() {
            fixed.push(format!("{rel} (changed)"));
        }
    }
    // anything Theames didn't write: removed (in the folder and in mods/, nothing deeper is used)
    for sub in ["", "mods"] {
        let Ok(rd) = std::fs::read_dir(dir.join(sub)) else { continue };
        for f in rd.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let rel = if sub.is_empty() { name.clone() } else { format!("{sub}/{name}") };
            if (sub.is_empty() && name == "mods") || expected.contains_key(&rel) {
                continue;
            }
            let gone = if f.path().is_dir() { std::fs::remove_dir_all(f.path()) } else { std::fs::remove_file(f.path()) };
            if gone.is_ok() {
                fixed.push(format!("{rel} (not Theames')"));
            }
        }
    }
    fixed
}

/// Uninstall: delete the extension (Teams drops it the next time it starts without it).
pub fn remove() {
    let _ = std::fs::remove_dir_all(dir());
}

fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn extension_id_matches_chromium() {
        // the id Chromium/WebView2 gave the prototype in that folder
        let p = std::path::Path::new("/Users/ewfer/Library/Containers/com.microsoft.teams2/Data/theames-ext");
        assert_eq!(super::id(p), "hjamcalmdjmkfoblalofnnolpldbadfm");
    }
}
