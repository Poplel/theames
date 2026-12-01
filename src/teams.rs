//! Launching Teams with the Theames extension.
//!
//! The new Teams renders in a Microsoft Edge WebView2, which takes extra browser arguments from
//! the `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` environment variable of the app it starts with.
//! Theames uses it to load its extension (see `extension`) and nothing else: Teams never gets a
//! debug port from Theames 2. A Teams that has one anyway (started by Theames 1.x) is restarted
//! without it.

use anyhow::{anyhow, Result};
use serde_json::Value;

use crate::config::Config;

/// The WebView2 arguments Teams starts with: the Theames extension only.
pub fn browser_arg_env() -> String {
    let args = crate::extension::browser_args();
    if dev_debug_port() {
        return format!("{args} --remote-debugging-port=9222");
    }
    args
}

/// Development builds only (never a release): `THEAMES_DEV_DEBUG_PORT=1` also opens a debug port,
/// to look inside Teams while working on Theames, and stops Theames restarting Teams over it.
pub fn dev_debug_port() -> bool {
    cfg!(debug_assertions) && std::env::var_os("THEAMES_DEV_DEBUG_PORT").is_some()
}

/// GET a DevTools HTTP endpoint (blocking).
fn http_get(port: u16, path: &str) -> Result<String> {
    let url = format!("http://127.0.0.1:{port}{path}");
    let body = ureq::get(&url).call()?.body_mut().read_to_string()?;
    Ok(body)
}

/// The browser-level WebSocket URL, if a debug port is answering (only used to spot one).
fn browser_ws_url(port: u16) -> Result<String> {
    let body = http_get(port, "/json/version")?;
    let v: Value = serde_json::from_str(&body)?;
    v.get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no webSocketDebuggerUrl in /json/version"))
}

/// Is a WebView2 debug port open (Teams started by Theames 1.x, or by hand)? Theames 2 closes it.
pub fn debug_port_open(port: u16) -> bool {
    browser_ws_url(port).is_ok()
}

/// Is any Teams WebView process running with a debugging flag (a port on any number, or a pipe),
/// however it was started? Theames never adds one (except a development build asked to).
pub fn debug_flag_running() -> bool {
    if dev_debug_port() {
        return false;
    }
    webview_command_lines().iter().any(|l| l.contains("--remote-debugging-port") || l.contains("--remote-debugging-pipe") || l.contains("--remote-debugging-io-pipes"))
}

/// Is Teams running?
pub fn is_running(config: &Config) -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("pgrep").args(["-x", &config.mac.process_name]).stdout(std::process::Stdio::null())
            .status().map(|s| s.success()).unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        windows_teams_running(config)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = config;
        false
    }
}

/// Start Teams with the extension (it isn't running), and make sure it did start: a Teams that was
/// still shutting down can swallow the first launch.
pub fn launch(config: &Config) -> Result<()> {
    for _ in 0..2 {
        spawn_teams(config)?;
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            if is_running(config) {
                return Ok(());
            }
        }
    }
    Err(anyhow!("Teams didn't start"))
}

/// Quit Teams completely: every one of its processes, so the next launch is a fresh one.
pub fn close(config: &Config) {
    kill_teams(config);
    for _ in 0..40 {
        if !any_teams_process(config) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    // still there: force-quit exactly Teams' own processes (by process id, never by a pattern that
    // could match another program that merely mentions Teams)
    #[cfg(target_os = "macos")]
    for (pid, _) in teams_processes() {
        let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
}

/// Teams' own processes (pid, command line): those whose program is inside a Microsoft Teams.app.
/// Matched on the program itself, not anywhere in the command line, so another process that only
/// mentions Teams (a terminal, an editor) is never taken for it.
#[cfg(target_os = "macos")]
fn teams_processes() -> Vec<(u32, String)> {
    let Ok(out) = std::process::Command::new("ps").args(["-axww", "-o", "pid=,args="]).output() else { return Vec::new() };
    parse_teams_processes(&String::from_utf8_lossy(&out.stdout))
}
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_teams_processes(ps: &str) -> Vec<(u32, String)> {
    ps.lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (pid, args) = l.split_once(' ')?;
            let program = args.split(" --").next().unwrap_or("");
            if !(program.starts_with('/') && program.contains("/Microsoft Teams.app/Contents/")) {
                return None;
            }
            Some((pid.parse().ok()?, args.to_string()))
        })
        .collect()
}

/// Quit Teams and start it again with the extension (and no debug port).
pub fn restart(config: &Config) -> Result<()> {
    close(config);
    launch(config)
}

fn any_teams_process(config: &Config) -> bool {
    #[cfg(target_os = "macos")]
    {
        let _ = config;
        !teams_processes().is_empty()
    }
    #[cfg(not(target_os = "macos"))]
    {
        is_running(config)
    }
}

/// The command lines of Teams' WebView (the browser it draws in).
fn webview_command_lines() -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        // the WebView's browser process itself (its program, not a command line that mentions it)
        teams_processes().into_iter().map(|(_, args)| args)
            .filter(|a| a.split(" --").next().unwrap_or("").ends_with("/MacOS/Microsoft Teams WebView"))
            .collect()
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let Ok(out) = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "Get-CimInstance Win32_Process -Filter \"Name='msedgewebview2.exe'\" | ForEach-Object { $_.CommandLine }"])
            .creation_flags(0x0800_0000)
            .output() else { return Vec::new() };
        String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.to_lowercase().contains("msteams")).map(str::to_string).collect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// Teams' WebView profiles (where its browser keeps its settings and installed extensions).
fn webview_profiles() -> Vec<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    let base = dirs::home_dir().map(|h| h.join("Library/Containers/com.microsoft.teams2/Data/Library/Application Support/Microsoft/MSTeams/EBWebView"));
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA").map(|l| std::path::PathBuf::from(l).join("Packages/MSTeams_8wekyb3d8bbwe/LocalCache/Microsoft/MSTeams/EBWebView"));
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let base: Option<std::path::PathBuf> = None;
    let Some(base) = base else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(&base) else { return Vec::new() };
    rd.flatten().map(|e| e.path()).filter(|p| p.join("Preferences").is_file() || p.join("Secure Preferences").is_file()).collect()
}

/// An extension found in Teams' browser profile that isn't Teams' or Theames'.
pub struct ForeignExtension {
    pub what: String,
    /// Its installed files, removed while Teams is closed.
    pub files: Option<std::path::PathBuf>,
}

/// Extensions Teams' browser has on record (or installed) that Theames can't verify as its own or as
/// one of Teams' built-ins. Allowed: built-in ("component") extensions whose files are inside the
/// Teams app itself, and folders passed on the command line - those only run when Teams is started
/// with them, which `foreign_extension_flag` watches. Anything else (installed from a package or a
/// store, registered by another program, an unpacked folder) is foreign.
pub fn foreign_extension_records() -> Vec<ForeignExtension> {
    let inside_teams = |p: &str| {
        !p.contains('/') && !p.contains('\\') // relative: inside the WebView runtime
            || p.contains("Microsoft Teams.app/Contents/") || p.to_lowercase().contains("windowsapps") && p.to_lowercase().contains("msteams")
    };
    let mut out: Vec<ForeignExtension> = Vec::new();
    for profile in webview_profiles() {
        let pname = profile.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        for file in ["Preferences", "Secure Preferences"] {
            let Ok(text) = std::fs::read_to_string(profile.join(file)) else { continue };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
            let Some(settings) = v["extensions"]["settings"].as_object() else { continue };
            for (id, e) in settings {
                let location = e["location"].as_i64().unwrap_or(-1);
                let path = e["path"].as_str().unwrap_or("");
                let ok = match location {
                    5 | 10 => inside_teams(path), // built in (component)
                    8 => true,                    // command line: only runs if Teams is started with it
                    _ => false,
                };
                if !ok && !out.iter().any(|f| f.what.contains(id.as_str())) {
                    let name = e["manifest"]["name"].as_str().unwrap_or("");
                    out.push(ForeignExtension {
                        what: format!("an extension Theames doesn't know is installed in Teams ({id}{}{})", if name.is_empty() { "" } else { ", " }, name),
                        files: Some(profile.join("Extensions").join(id)).filter(|p| p.is_dir()),
                    });
                }
            }
        }
        // packaged extensions Teams' browser installed (Teams itself installs none)
        if let Ok(rd) = std::fs::read_dir(profile.join("Extensions")) {
            for e in rd.flatten() {
                let id = e.file_name().to_string_lossy().into_owned();
                if e.path().is_dir() && !id.starts_with('.') && !out.iter().any(|f| f.what.contains(&id)) {
                    out.push(ForeignExtension { what: format!("an extension Theames doesn't know is installed in Teams ({id}, in {pname})"), files: Some(e.path()) });
                }
            }
        }
    }
    out
}

/// Is Teams loading any extension other than Theames' own (another --load-extension folder, more
/// than one, or another way of adding extensions)? Returns what was found. A Teams with no
/// extension flag at all isn't this (it's handled as "started without the extension").
pub fn foreign_extension_flag() -> Option<String> {
    let ours = crate::extension::dir().to_string_lossy().into_owned();
    for line in webview_command_lines() {
        let mut found = Vec::new();
        for (i, _) in line.match_indices("--load-extension=") {
            let rest = &line[i + "--load-extension=".len()..];
            let value = if let Some(q) = rest.strip_prefix('"') { q.split('"').next().unwrap_or("") } else { rest.split(' ').next().unwrap_or("") };
            found.push(value.to_string());
        }
        if found.iter().any(|v| v != &ours) || found.len() > 1 {
            return Some(format!("another extension was being loaded into Teams ({})", found.iter().filter(|v| **v != ours).cloned().collect::<Vec<_>>().join(", ")));
        }
        for flag in ["--load-component-extension", "--disable-extensions-except", "--extensions-install-verification", "--enable-unsafe-extension-debugging"] {
            if line.contains(flag) {
                return Some(format!("Teams was started with {flag}"));
            }
        }
    }
    None
}

/// Windows: Theames is what the taskbar button starts, so bring an already running Teams forward.
#[cfg(target_os = "windows")]
pub fn bring_forward(config: &Config) {
    show_teams(config);
}

#[cfg(target_os = "macos")]
fn kill_teams(config: &Config) {
    // Quit gracefully first so Teams closes all its windows cleanly; a hard
    // kill can leave an orphaned blank window behind.
    let _ = std::process::Command::new("osascript")
        .args([
            "-e",
            &format!("tell application \"{}\" to quit", config.mac.app_name),
        ])
        .status();

    // Wait up to ~5s for it to exit.
    for _ in 0..25 {
        let alive = std::process::Command::new("pgrep")
            .args(["-x", &config.mac.process_name])
            .stdout(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !alive {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    // Fallback: force-kill any stragglers (exactly Teams' own processes, by pid).
    let _ = std::process::Command::new("pkill")
        .args(["-x", &config.mac.process_name])
        .status();
    for (pid, _) in teams_processes() {
        let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
}

#[cfg(target_os = "windows")]
fn kill_teams(config: &Config) {
    use std::os::windows::process::CommandExt;
    if !windows_teams_running(config) {
        return;
    }
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/IM", &config.windows.process_name])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW: no console flash
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    std::thread::sleep(std::time::Duration::from_millis(800));
}

/// Is a Teams process running (even with no window, e.g. closed to the tray)?
#[cfg(target_os = "windows")]
fn windows_teams_running(config: &Config) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("IMAGENAME eq {}", config.windows.process_name), "/FO", "CSV", "/NH"])
        .creation_flags(0x0800_0000)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase().contains(&config.windows.process_name.to_lowercase()))
        .unwrap_or(false)
}

/// Bring a running Teams to the front. Closing Teams' window leaves it running in the tray, so
/// clicking the Theames taskbar button must show its window again: starting Teams' launcher once
/// more hands that to the running instance, the same as clicking Teams' own icon.
#[cfg(target_os = "windows")]
fn show_teams(config: &Config) {
    match resolve_windows_teams(config) {
        Ok(exe) => {
            let _ = std::process::Command::new(exe)
                .env("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", browser_arg_env())
                .spawn();
        }
        Err(e) => eprintln!("[theames] couldn't bring Teams to the front: {e}"),
    }
}

#[cfg(target_os = "macos")]
fn spawn_teams(config: &Config) -> Result<()> {
    let env = format!(
        "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS={}",
        browser_arg_env()
    );
    std::process::Command::new("open")
        .arg("-a")
        .arg(&config.mac.app_name)
        .arg("--env")
        .arg(&env)
        .status()?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn spawn_teams(config: &Config) -> Result<()> {
    let exe = resolve_windows_teams(config)?;
    std::process::Command::new(exe)
        .env(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            browser_arg_env(),
        )
        .spawn()?;
    Ok(())
}

/// Where to start Teams from on Windows: the configured path; else Teams' App Execution Alias
/// (`ms-teams.exe` in %LOCALAPPDATA%\Microsoft\WindowsApps), the supported way to start a packaged
/// app that still passes our environment (the debug port) on; else a scan of WindowsApps, which
/// normal accounts usually aren't allowed to list.
#[cfg(target_os = "windows")]
fn resolve_windows_teams(config: &Config) -> Result<std::path::PathBuf> {
    use std::path::PathBuf;
    if !config.windows.teams_path.is_empty() {
        return Ok(PathBuf::from(&config.windows.teams_path));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let aliases = PathBuf::from(local).join("Microsoft").join("WindowsApps");
        for alias in [aliases.join("ms-teams.exe"), aliases.join("MSTeams_8wekyb3d8bbwe").join("ms-teams.exe")] {
            // An execution alias is a reparse point that can't be followed, so don't use exists().
            if std::fs::symlink_metadata(&alias).is_ok() {
                return Ok(alias);
            }
        }
    }
    let program_files =
        std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".to_string());
    let windows_apps = PathBuf::from(program_files).join("WindowsApps");
    let mut matches: Vec<PathBuf> = std::fs::read_dir(&windows_apps)
        .map_err(|e| anyhow!("could not find Microsoft Teams (no ms-teams.exe alias, and {} isn't readable: {e})", windows_apps.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("MSTeams_") && n.ends_with("_x64__8wekyb3d8bbwe"))
                .unwrap_or(false)
        })
        .collect();
    matches.sort();
    matches
        .pop()
        .map(|p| p.join("ms-teams.exe"))
        .ok_or_else(|| anyhow!("could not find Teams under {}", windows_apps.display()))
}

/// Minimal clone of the fields the blocking launch needs.
pub fn config_clone(config: &Config) -> Config {
    Config {
        debug_port: config.debug_port,
        mac: crate::config::MacConfig {
            app_name: config.mac.app_name.clone(),
            process_name: config.mac.process_name.clone(),
        },
        windows: crate::config::WindowsConfig {
            teams_path: config.windows.teams_path.clone(),
            process_name: config.windows.process_name.clone(),
        },
        selection: crate::config::Selection::default(),
        variables: Default::default(),
        applied_icon: None,
        login_item_path: None,
        welcomed: false,
        pin_attempted: false,
        auto_check: false,
        theme_updates_off: Vec::new(),
        channel_port: 0,
        security_lockout_until: 0,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_teams_own_programs_count() {
        let ps = "  101 /Applications/Microsoft Teams.app/Contents/Helpers/Microsoft Teams WebView.app/Contents/MacOS/Microsoft Teams WebView --embedded-browser-webview=1 --load-extension=/x\n\
                  202 /bin/zsh -c open -a \"Microsoft Teams\" --env WEBVIEW2=--remote-debugging-port=9333 # Microsoft Teams.app/Contents/ Microsoft Teams WebView\n\
                  303 /usr/bin/grep Microsoft Teams.app/Contents/\n\
                  404 /Applications/Microsoft Teams.app/Contents/MacOS/MSTeams\n";
        let found: Vec<u32> = super::parse_teams_processes(ps).into_iter().map(|(p, _)| p).collect();
        assert_eq!(found, vec![101, 404], "a shell or grep that mentions Teams is not Teams");
    }
}
