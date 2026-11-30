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

/// Write the extension's files (everything but `mods/`, which `write_mod` fills on demand).
pub fn write(port: u16, server_pub_b64: &str, token_b64: Option<&str>) -> Result<()> {
    let dir = dir();
    std::fs::create_dir_all(dir.join("mods")).with_context(|| format!("creating {}", dir.display()))?;
    let version = env!("CARGO_PKG_VERSION");
    // the service worker's file name changes with each build: WebView2 keeps running a cached
    // worker for an unchanged name, even when the file and version changed
    let build = &crate::trust::sha256_hex(BACKGROUND.as_bytes())[..10];
    let worker = format!("background-{build}.js");
    for f in std::fs::read_dir(&dir)?.flatten() {
        let n = f.file_name().to_string_lossy().into_owned();
        if n.starts_with("background-") && n != worker {
            let _ = std::fs::remove_file(f.path());
        }
    }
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
    write_file(&dir.join("manifest.json"), serde_json::to_string_pretty(&manifest)?.as_bytes())?;
    write_file(&dir.join("shim.js"), SHIM.replace("__EXT_ID__", &id(&dir)).as_bytes())?;
    write_file(&dir.join("bootstrap.js"), BOOTSTRAP.as_bytes())?;
    write_file(&dir.join(&worker), BACKGROUND.as_bytes())?;
    write_pair(port, server_pub_b64, token_b64)
}

/// `pair.json`: how the extension finds and checks Theames (and, while unpaired, the token).
pub fn write_pair(port: u16, server_pub_b64: &str, token_b64: Option<&str>) -> Result<()> {
    let mut pair = json!({ "port": port, "server": server_pub_b64 });
    if let Some(t) = token_b64 {
        pair["token"] = json!(t);
    }
    write_file(&dir().join("pair.json"), serde_json::to_string(&pair)?.as_bytes())
}

/// Write one mod's code as an extension file the browser can inject. Returns its path inside
/// the extension (`mods/<sha256>.js`); the hash covers the code, so a changed mod is a new file.
pub fn write_mod(name: &str, source: &str) -> Result<(String, String)> {
    let hash = crate::trust::sha256_hex(source.as_bytes());
    let rel = format!("mods/{hash}.js");
    let path = dir().join(&rel);
    if !path.exists() {
        let body = format!(
            "window.__theamesRunMod && window.__theamesRunMod({}, {}, function () {{\n{}\n}});\n",
            serde_json::to_string(name)?,
            serde_json::to_string(&hash)?,
            source
        );
        write_file(&path, body.as_bytes())?;
    }
    Ok((rel, hash))
}

/// Remove mod files nothing refers to any more.
pub fn prune_mods(keep: &[String]) {
    let Ok(rd) = std::fs::read_dir(dir().join("mods")) else { return };
    for f in rd.flatten() {
        let rel = format!("mods/{}", f.file_name().to_string_lossy());
        if !keep.contains(&rel) {
            let _ = std::fs::remove_file(f.path());
        }
    }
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
