//! The page->Theames request handlers. The injected UI calls these by name
//! over the CDP binding; each returns JSON data plus whether the change should
//! trigger a reinject of all pages.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::config::{Config, Selection};
use crate::inject;
use crate::theame::{self, Theame};

/// State shared between the event loop and the request handlers.
pub struct Shared {
    pub config: Mutex<Config>,
    pub themes_dir: PathBuf,
    /// What the last update check found (shown in the panel).
    pub update: Mutex<crate::update::Status>,
    /// Signalled when theme files changed under the pages (an update): re-apply everywhere.
    pub reapply: tokio::sync::Notify,
}

impl Shared {
    pub async fn theme(&self) -> Result<inject::Theme> {
        let cfg = self.config.lock().await;
        inject::build_theme(&self.themes_dir, &cfg)
    }
}

/// macOS: bring the Teams app icon in line with the selected icon (see `appicon::sync`). It may
/// show the admin prompt, so it runs on a blocking thread and never holds the config lock while
/// waiting for the user.
#[cfg(target_os = "macos")]
pub async fn sync_teams_icon(shared: Arc<Shared>) {
    let (dir, icon, applied) = {
        let cfg = shared.config.lock().await;
        (shared.themes_dir.clone(), cfg.selection.icon.clone(), cfg.applied_icon.clone())
    };
    let before = applied.clone();
    let now = match tokio::task::spawn_blocking(move || crate::appicon::sync(&dir, icon.as_deref(), applied.as_deref())).await {
        Ok(Ok(now)) => now,
        Ok(Err(e)) => return crate::appicon::explain_failure(&e),
        Err(e) => return eprintln!("[theames] icon task failed: {e}"),
    };
    if now != before {
        let mut cfg = shared.config.lock().await;
        cfg.applied_icon = now;
        cfg.save().ok();
    }
}

/// Whether the handled request should re-apply the theme in place afterwards.
/// The page applies changes reversibly (enables/disables mods, swaps styles),
/// so no reloads are ever needed.
#[derive(Clone, Copy, PartialEq)]
pub enum Reinject {
    None,
    Apply,
    /// Remove Theames from every page, undo its system changes, and quit.
    Uninstall,
}

/// Handle one request. Returns (response data, follow-up action).
pub async fn handle(shared: &Arc<Shared>, action: &str, payload: Value) -> Result<(Value, Reinject)> {
    match action {
        "list" => Ok((list(shared).await, Reinject::None)),
        "getTheme" => Ok((serde_json::to_value(shared.theme().await?)?, Reinject::None)),
        "setSelection" => {
            let selection: Selection = serde_json::from_value(payload)?;
            let mut cfg = shared.config.lock().await;
            #[cfg(any(target_os = "macos", windows))]
            let icon_changed = cfg.selection.icon != selection.icon;
            cfg.selection = selection;
            cfg.save()?;
            #[cfg(target_os = "macos")]
            if icon_changed {
                // May show the admin prompt, so don't hold up the request.
                tokio::spawn(sync_teams_icon(shared.clone()));
            }
            #[cfg(windows)]
            if icon_changed {
                let (dir, icon) = (shared.themes_dir.clone(), cfg.selection.icon.clone());
                tokio::task::spawn_blocking(move || match crate::winshell::sync_shortcuts(&dir, icon.as_deref(), false) {
                    Ok(icon) => crate::wintaskbar::set_icon(icon),
                    Err(e) => eprintln!("[theames] shortcuts: {e}"),
                });
            }
            Ok((json!({ "ok": true }), Reinject::Apply))
        }
        "reinject" => Ok((json!({ "ok": true }), Reinject::Apply)),
        "uninstall" => Ok((json!({ "ok": true }), Reinject::Uninstall)),
        // payload: { file, name, value }  (value null/absent = back to the default)
        "setVariable" => {
            let file = payload["file"].as_str().ok_or_else(|| anyhow!("setVariable: missing file"))?.to_string();
            let name = payload["name"].as_str().ok_or_else(|| anyhow!("setVariable: missing name"))?.to_string();
            let mut cfg = shared.config.lock().await;
            match payload["value"].as_str() {
                Some(v) => {
                    cfg.variables.entry(file).or_default().insert(name, v.to_string());
                }
                None => {
                    if let Some(map) = cfg.variables.get_mut(&file) {
                        map.remove(&name);
                    }
                }
            }
            cfg.save()?;
            Ok((json!({ "ok": true }), Reinject::Apply))
        }
        // Settings: the "check automatically" toggle, status, and what's available to install.
        "getUpdates" => Ok((crate::update::status_json(shared).await, Reinject::None)),
        "setAutoCheck" | "setAutoUpdate" => {
            let on = payload["on"].as_bool().ok_or_else(|| anyhow!("setAutoCheck: missing on"))?;
            {
                let mut cfg = shared.config.lock().await;
                cfg.auto_check = on;
                cfg.save()?;
            }
            if on {
                tokio::spawn(crate::update::check(shared.clone()));
            }
            Ok((crate::update::status_json(shared).await, Reinject::None))
        }
        // payload: { which: "all" | "app" | <theme file> } - only ever on the user's click
        "installUpdates" => {
            let which = match payload["which"].as_str() {
                None | Some("all") => crate::update::Which::All,
                Some(id) => crate::update::Which::One(id.to_string()),
            };
            tokio::spawn(crate::update::install_updates(shared.clone(), which));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok((crate::update::status_json(shared).await, Reinject::None))
        }
        // payload: { file, on } - one theme's own "Check for updates" toggle
        "setThemeAutoUpdate" => {
            let file = payload["file"].as_str().ok_or_else(|| anyhow!("setThemeAutoUpdate: missing file"))?.to_string();
            let on = payload["on"].as_bool().ok_or_else(|| anyhow!("setThemeAutoUpdate: missing on"))?;
            {
                let mut cfg = shared.config.lock().await;
                cfg.theme_updates_off.retain(|f| !f.eq_ignore_ascii_case(&file));
                if !on {
                    cfg.theme_updates_off.push(file);
                }
                cfg.save()?;
            }
            if on {
                tokio::spawn(crate::update::check(shared.clone()));
            }
            Ok((json!({ "ok": true }), Reinject::None))
        }
        "checkUpdates" => {
            tokio::spawn(crate::update::check(shared.clone()));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok((crate::update::status_json(shared).await, Reinject::None))
        }
        // payload: { file } - ask the user, in a native Theames dialog, to trust this file as it is now
        "trustTheme" => {
            let file = payload["file"].as_str().ok_or_else(|| anyhow!("trustTheme: missing file"))?.to_string();
            if file.contains(['/', '\\']) || !file.to_lowercase().ends_with(".theame") {
                return Err(anyhow!("trustTheme: bad file name"));
            }
            let t = Theame::open_unverified(&shared.themes_dir.join(&file))?;
            let (name, version, sha, state) = (t.manifest.name.clone(), t.manifest.version.clone(), t.sha256(), t.trust_state()?);
            if state == crate::trust::State::Trusted {
                return Ok((json!({ "trusted": true }), Reinject::None));
            }
            let ok = tokio::task::spawn_blocking(move || crate::confirm_trust(&name, &version, &file, &sha, state == crate::trust::State::Changed).then_some((file, sha)))
                .await?;
            match ok {
                Some((file, sha)) => {
                    crate::trust::trust(&file, &sha)?;
                    println!("[theames] the user trusted {file} ({sha})");
                    Ok((json!({ "trusted": true }), Reinject::Apply))
                }
                None => Ok((json!({ "trusted": false }), Reinject::None)),
            }
        }
        // payload: { file } - the panel's Remove: the file moves to <data>/removed (so it can be put
        // back by hand), its trusted hash is forgotten, and nothing selected from it stays on.
        "removeTheme" => {
            let file = payload["file"].as_str().ok_or_else(|| anyhow!("removeTheme: missing file"))?.to_string();
            if file.contains(['/', '\\']) || file.starts_with('.') || !file.to_lowercase().ends_with(".theame") {
                return Err(anyhow!("removeTheme: bad file name"));
            }
            let src = shared.themes_dir.join(&file);
            if !src.is_file() {
                return Err(anyhow!("removeTheme: no such theme"));
            }
            let bin = crate::config::base_dir().join("removed");
            std::fs::create_dir_all(&bin)?;
            let mut dest = bin.join(&file);
            if dest.exists() {
                let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                dest = bin.join(format!("{}.{stamp}.theame", file.trim_end_matches(".theame")));
            }
            std::fs::rename(&src, &dest)?;
            crate::trust::forget(&file).ok();
            {
                let mut cfg = shared.config.lock().await;
                let from = |r: &str| r.split("::").next() == Some(file.as_str());
                cfg.selection.mods.retain(|r| !from(r));
                if cfg.selection.background.as_deref().is_some_and(from) { cfg.selection.background = None; }
                if cfg.selection.chats.as_deref().is_some_and(from) { cfg.selection.chats = None; }
                if cfg.selection.icon.as_deref() == Some(file.as_str()) { cfg.selection.icon = None; }
                cfg.variables.remove(&file);
                cfg.theme_updates_off.retain(|f| !f.eq_ignore_ascii_case(&file));
                cfg.save()?;
            }
            println!("[theames] removed {file} (moved to {})", dest.display());
            Ok((json!({ "ok": true }), Reinject::Apply))
        }
        "openFolder" => {
            open_folder(&shared.themes_dir);
            Ok((json!({ "ok": true }), Reinject::None))
        }
        other => Err(anyhow!("unknown action: {other}")),
    }
}

/// Installed themes (with their declared components) plus the current selection.
async fn list(shared: &Arc<Shared>) -> Value {
    let cfg = shared.config.lock().await;
    let mut themes = Vec::new();
    for file in theame::list(&shared.themes_dir) {
        // unverified: this only describes the file and its trust state; nothing from it is applied here
        match Theame::open_unverified(&shared.themes_dir.join(&file)) {
            Ok(t) => {
                let trust = t.trust_state().unwrap_or(crate::trust::State::New);
                let values = t.variable_values(cfg.variables.get(&file));
                let variables: Vec<Value> = t
                    .manifest
                    .variables
                    .iter()
                    .map(|v| {
                        json!({
                            "name": v.name,
                            "label": if v.label.is_empty() { v.name.clone() } else { v.label.clone() },
                            "type": v.kind,
                            "default": v.default,
                            "min": v.min,
                            "max": v.max,
                            "step": v.step,
                            "value": values.get(&v.name).cloned().unwrap_or_else(|| v.default.clone()),
                        })
                    })
                    .collect();
                themes.push(json!({
                    "file": file,
                    "name": t.manifest.name,
                    "version": t.manifest.version,
                    "author": t.manifest.author,
                    "mods": t.manifest.mods.iter().map(|m| &m.name).collect::<Vec<_>>(),
                    "backgrounds": t.manifest.backgrounds.iter().map(|b| &b.name).collect::<Vec<_>>(),
                    "chats": t.manifest.chats.iter().map(|c| &c.name).collect::<Vec<_>>(),
                    "hasIcon": t.manifest.icon.is_some(),
                    "autoUpdate": !cfg.theme_updates_off.iter().any(|f| f.eq_ignore_ascii_case(&file)),
                    "trust": trust,
                    "sha256": t.sha256(),
                    "variables": variables,
                }));
            }
            Err(e) => eprintln!("[theames] {e}"),
        }
    }
    json!({ "themes": themes, "selection": cfg.selection, "theamesIcon": theames_icon_available(), "version": env!("CARGO_PKG_VERSION") })
}

fn open_folder(dir: &PathBuf) {
    std::fs::create_dir_all(dir).ok();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(dir).status();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(dir).status();
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(dir).status();
}

/// Can Theames offer its own icon for Teams? (macOS, running from Theames.app.)
fn theames_icon_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::appicon::theames_icon().is_some()
    }
    #[cfg(windows)]
    {
        true
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}
