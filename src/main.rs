//! Theames launcher: starts Teams with the Theames extension (never a debug port), keeps the
//! extension's files and the encrypted channel to it (see `extension`, `channel`), answers the
//! in-Teams panel, and stays running while Teams does (on macOS, between Teams sessions too).

// Headless on Windows: no console window (the app has no UI of its own).
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(target_os = "macos")]
mod appicon;
mod bridge;
mod channel;
mod config;
#[cfg(target_os = "macos")]
mod dock;
mod extension;
mod inject;
mod instance;
mod notify;
mod teams;
mod theame;
mod trust;

/// Ask the user, in a native Theames dialog (not something a script in Teams can answer), whether
/// to trust a theme file as it is now. Blocks until answered; call off the async threads.
pub fn confirm_trust(name: &str, version: &str, file: &str, sha256: &str, changed: bool) -> bool {
    let title = if changed {
        format!("\u{201c}{name}\u{201d} has changed. Trust the new version?")
    } else {
        format!("Trust the theme \u{201c}{name}\u{201d}?")
    };
    let text = format!(
        "{}\n\nFile: {file}\nVersion: {version}\nSHA-256: {sha256}\n\nThemes can run code inside Teams. Only trust files you got from a source you trust.",
        if changed {
            "This file is different from the version you trusted. If you didn't change or update it yourself, something else did: choose Don't Trust."
        } else {
            "This file was added to your themes folder outside Theames' own updates."
        }
    );
    #[cfg(target_os = "macos")]
    {
        if !dock::in_bundle() {
            eprintln!("[theames] can't ask about trusting {file} outside Theames.app (no event loop); not trusted");
            return false;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        dispatch2::DispatchQueue::main().exec_async(move || {
            let ok = objc2::MainThreadMarker::new().map(|mtm| onboarding::confirm_trust(mtm, &title, &text)).unwrap_or(false);
            let _ = tx.send(ok);
        });
        rx.recv().unwrap_or(false)
    }
    #[cfg(windows)]
    {
        winshell::confirm(&title, &text)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (title, text);
        false
    }
}
mod update;
#[cfg(windows)]
mod winshell;
#[cfg(windows)]
mod wintaskbar;
#[cfg(target_os = "macos")]
mod onboarding;
#[cfg(any(target_os = "macos", windows))]
mod uninstall;

use anyhow::Result;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use bridge::Shared;
use config::Config;

/// The launcher's shared state, reachable from the channel (for the one-time welcome).
static SHARED: std::sync::OnceLock<Arc<Shared>> = std::sync::OnceLock::new();
/// Set while the welcome splash is still to be shown (first time Theames is up in Teams).
static WELCOME_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn main() -> Result<()> {
    // Elevated helper run (from the admin prompt) that only sets/clears the Teams icon.
    #[cfg(target_os = "macos")]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let Some(code) = appicon::helper_main(&args) {
            std::process::exit(code);
        }
    }
    // Windows: throwaway helper that pins the shortcut through the taskbar's pin list.
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let Some(code) = winshell::pin_helper(&args) {
            std::process::exit(code);
        }
    }
    redirect_output_to_log();
    println!("[theames] --- start v{} ---", env!("CARGO_PKG_VERSION"));
    update::startup();
    #[cfg(any(target_os = "macos", windows))]
    if std::env::args().any(|a| a == "--uninstall") {
        return uninstall::run();
    }
    // From Theames.app on macOS the system needs a real application on the main thread.
    #[cfg(target_os = "macos")]
    if dock::in_bundle() {
        return dock::run(run_blocking);
    }
    #[cfg(windows)]
    {
        let res = run_blocking();
        if let Err(e) = &res {
            eprintln!("[theames] fatal: {e:#}");
            show_error(&format!("Theames couldn't start:\n\n{e:#}"));
        }
        return res;
    }
    #[cfg(not(windows))]
    run_blocking()
}

fn run_blocking() -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

/// Launched from Finder / the Dock there is no terminal, so everything the launcher prints
/// would vanish. Send stdout/stderr to `theames.log` in the data dir instead (a terminal keeps
/// its output). The log starts over once it passes 1 MB.
#[cfg(unix)]
fn redirect_output_to_log() {
    use std::io::IsTerminal;
    use std::os::fd::AsRawFd;
    if std::io::stdout().is_terminal() {
        return;
    }
    let dir = config::base_dir();
    std::fs::create_dir_all(&dir).ok();
    let path = dir.join("theames.log");
    if std::fs::metadata(&path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        std::fs::remove_file(&path).ok();
    }
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    unsafe extern "C" {
        fn dup2(old: i32, new: i32) -> i32;
    }
    // SAFETY: plain dup2 of a valid, open fd onto stdout/stderr; the duplicates outlive `file`.
    unsafe {
        dup2(file.as_raw_fd(), 1);
        dup2(file.as_raw_fd(), 2);
    }
}

/// Windows: the launcher has no console (windows_subsystem), so send stdout/stderr to
/// `theames.log` in the data dir. Rust looks the standard handles up on every write, so pointing
/// them at the log file is enough. The log starts over once it passes 1 MB.
#[cfg(windows)]
fn redirect_output_to_log() {
    use std::os::windows::io::AsRawHandle;
    unsafe extern "system" {
        fn SetStdHandle(which: u32, handle: *mut std::ffi::c_void) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    let dir = config::base_dir();
    std::fs::create_dir_all(&dir).ok();
    let path = dir.join("theames.log");
    if std::fs::metadata(&path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        std::fs::remove_file(&path).ok();
    }
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    // SAFETY: valid handle of an open file, kept open for the life of the process (forgotten).
    unsafe {
        SetStdHandle(STD_OUTPUT_HANDLE, file.as_raw_handle() as _);
        SetStdHandle(STD_ERROR_HANDLE, file.as_raw_handle() as _);
    }
    std::mem::forget(file);
}

/// Windows: show a fatal error, since there's no console to print it to.
#[cfg(windows)]
fn show_error(message: &str) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(hwnd: *mut std::ffi::c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (text, caption) = (wide(message), wide("Theames"));
    // SAFETY: NUL-terminated UTF-16 buffers that outlive the call. MB_ICONERROR = 0x10.
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), 0x10);
    }
}

async fn run() -> Result<()> {
    // One launcher at a time: take over from any running one before touching Teams.
    let _instance = instance::acquire()?;
    #[allow(unused_mut)]
    let mut config = Config::load()?;
    let themes_dir = config::themes_dir();
    std::fs::create_dir_all(&themes_dir).ok();
    println!(
        "[theames] themes dir: {} ({} installed)",
        themes_dir.display(),
        theame::list(&themes_dir).len()
    );
    // Before any theme is opened: every theme file is checked against it on load.
    if let Err(e) = trust::init(&config::base_dir(), &themes_dir) {
        eprintln!("[theames] SECURITY: couldn't load the theme trust store ({e:#}); no themes will be applied");
    }

    // From Theames.app on macOS, Theames is a background app that stays running between Teams
    // sessions and re-attaches whenever Teams comes back.
    #[cfg(target_os = "macos")]
    let resident = dock::in_bundle();
    #[cfg(not(target_os = "macos"))]
    let resident = false;
    #[cfg(target_os = "macos")]
    if resident {
        dock::set_session_env();
        let here = dock::bundle_path();
        if here.is_some() && config.login_item_path != here && dock::register_login_item() {
            config.login_item_path = here;
            config.save().ok();
        }
    }

    WELCOME_PENDING.store((resident || cfg!(windows)) && !config.welcomed, std::sync::atomic::Ordering::SeqCst);

    // Windows: keep the themed "Theames" shortcut(s) in step (desktop one on first setup).
    #[cfg(windows)]
    {
        match winshell::sync_shortcuts(&themes_dir, config.selection.icon.as_deref(), !config.welcomed) {
            // Teams' taskbar button wears the same icon, under the Theames button.
            Ok(icon) => wintaskbar::start(icon),
            Err(e) => eprintln!("[theames] shortcuts: {e}"),
        }
        winshell::register_uninstall_entry();
        // Pin it to the taskbar once, on first setup.
        if !config.pin_attempted {
            winshell::pin_to_taskbar();
            config.pin_attempted = true;
            config.save().ok();
        }
    }
    let shared = Arc::new(Shared {
        config: Mutex::new(config),
        themes_dir,
        update: Mutex::new(update::Status::default()),
        reapply: tokio::sync::Notify::new(),
    });
    let _ = SHARED.set(shared.clone());
    tokio::spawn(update::run(shared.clone()));

    // Before Teams starts, so its Dock icon comes up themed.
    #[cfg(target_os = "macos")]
    bridge::sync_teams_icon(shared.clone()).await;

    // The extension's files and the encrypted channel it talks to Theames over.
    let chan = channel::start(shared.clone()).await?;

    supervise(&shared, &chan, resident).await
}

/// Security events (something other than Theames trying to change Teams: a debug port or pipe,
/// another extension, a changed Theames extension, a changed launch setting). Each one closes Teams
/// and opens it again clean, with a notification. The 10th within an hour closes Teams and keeps it
/// closed for the rest of that hour, with a dialog.
#[derive(Default)]
struct Guard {
    events: std::collections::VecDeque<Instant>,
    locked_until: Option<Instant>,
}
impl Guard {
    fn locked(&self) -> bool {
        self.locked_until.is_some_and(|t| Instant::now() < t)
    }
    /// A lockout saved by an earlier run (Theames restarted, or Windows' Theames quit with Teams).
    fn from_config(until_unix: u64) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let locked_until = (until_unix > now).then(|| Instant::now() + Duration::from_secs(until_unix - now));
        Guard { events: Default::default(), locked_until }
    }
}
const EVENTS_BEFORE_LOCKOUT: usize = 10;

async fn security_event(guard: &mut Guard, cfg: &Config, what: &str) {
    security_event_removing(guard, cfg, what, Vec::new()).await
}

/// `security_event`, also deleting `remove` (a foreign extension's installed files) once Teams is closed.
async fn security_event_removing(guard: &mut Guard, cfg: &Config, what: &str, remove: Vec<std::path::PathBuf>) {
    eprintln!("[theames] SECURITY: {what}");
    let now = Instant::now();
    guard.events.push_back(now);
    while guard.events.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(3600)) {
        guard.events.pop_front();
    }
    let n = guard.events.len();
    let c = teams::config_clone(cfg);
    let _ = tokio::task::spawn_blocking(move || teams::close(&c)).await;
    for dir in remove {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => eprintln!("[theames] SECURITY: removed {}", dir.display()),
            Err(e) => eprintln!("[theames] couldn't remove {}: {e}", dir.display()),
        }
    }
    if guard.locked() {
        notify::notify("Theames closed Microsoft Teams again", &format!("{what}. Teams stays closed for now."));
    } else if n >= EVENTS_BEFORE_LOCKOUT {
        let until = guard.events.front().copied().unwrap_or(now) + Duration::from_secs(3600);
        guard.locked_until = Some(until);
        if let Some(shared) = SHARED.get() {
            let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
                + until.saturating_duration_since(now).as_secs();
            let mut c = shared.config.lock().await;
            c.security_lockout_until = unix;
            c.save().ok();
        }
        let mins = until.saturating_duration_since(now).as_secs() / 60 + 1;
        eprintln!("[theames] SECURITY: {n} events in an hour; Teams stays closed for {mins} min");
        notify::alert(
            "Theames closed Microsoft Teams",
            &format!("{what}.\n\nThat's {n} security problems in the last hour, so Theames has closed Teams and won't open it again for about {mins} minutes. Something on this computer may be trying to take control of Teams: check it for software you don't recognise."),
        );
    } else {
        notify::notify("Theames restarted Microsoft Teams", &format!("{what}. Theames closed Teams and opened it again without it."));
        let c = teams::config_clone(cfg);
        if let Err(e) = tokio::task::spawn_blocking(move || teams::launch(&c)).await.unwrap_or_else(|e| Err(anyhow::anyhow!("{e}"))) {
            eprintln!("[theames] couldn't reopen Teams: {e:#}");
        }
    }
}

/// Keep Teams running with the extension and without a debug port, until Teams closes (Windows)
/// or for good (macOS, Theames.app). Teams with a debug port is restarted without it. After Teams
/// starts, its extension has to check in; if it doesn't, Teams is restarted with it (twice at most
/// per run, so a broken setup doesn't restart Teams forever).
async fn supervise(shared: &Arc<Shared>, chan: &Arc<channel::Channel>, resident: bool) -> Result<()> {
    let cfg = teams::config_clone(&*shared.config.lock().await);
    let blocking = |f: fn(&Config) -> Result<()>, c: &Config| {
        let c = teams::config_clone(c);
        tokio::task::spawn_blocking(move || f(&c))
    };
    let port_open = |port| tokio::task::spawn_blocking(move || !teams::dev_debug_port() && teams::debug_port_open(port));
    let running = |c: &Config| {
        let c = teams::config_clone(c);
        tokio::task::spawn_blocking(move || teams::is_running(&c))
    };

    let mut guard = Guard::from_config(shared.config.lock().await.security_lockout_until);
    if guard.locked() {
        eprintln!("[theames] SECURITY: Teams stays closed after too many security events (until the hour is up)");
    } else if port_open(cfg.debug_port).await? {
        println!("[theames] Teams has a debug port open; restarting it with the extension instead");
        blocking(teams::restart, &cfg).await??;
    } else if !running(&cfg).await? {
        println!("[theames] starting Teams with the extension");
        blocking(teams::launch, &cfg).await??;
    } else {
        // Windows: Theames is what the taskbar button starts, so show Teams (it may be in the tray).
        // Not when Theames restarted itself after an update: nobody asked for Teams then.
        #[cfg(target_os = "windows")]
        if !update::restarted() {
            teams::bring_forward(&cfg);
        }
    }

    let mut started = Instant::now();
    let mut connected = false;
    let mut restarts = 0;
    let mut was_running = true;
    let mut tick: u64 = 0;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        tick += 1;
        let is_running = running(&cfg).await?;
        if !is_running {
            if was_running {
                if !resident {
                    println!("[theames] Teams closed; exiting.");
                    return Ok(());
                }
                println!("[theames] Teams closed; waiting for it to start again.");
            }
            was_running = false;
            continue;
        }
        let came_back = !was_running;
        if came_back {
            // Teams came back (e.g. from its own Dock icon)
            started = Instant::now();
            connected = false;
            restarts = 0;
            was_running = true;
            // An update may have replaced the bundle (and dropped the icon) while Teams was closed.
            #[cfg(target_os = "macos")]
            bridge::sync_teams_icon(shared.clone()).await;
        }
        // Every 10 s (and when Teams starts): nothing but Theames may change how Teams starts, or
        // the extension Teams loads. Anything else is undone, and a Teams that may have loaded it
        // is restarted.
        let deep = came_back || tick % 5 == 0;
        if deep {
            #[cfg(target_os = "macos")]
            if resident && !dock::session_env_ok() {
                dock::set_session_env();
                security_event(&mut guard, &cfg, "Something changed how Teams starts on this Mac (Theames put it back)").await;
                started = Instant::now();
                connected = false;
                continue;
            }
            let records = tokio::task::spawn_blocking(teams::foreign_extension_records).await.unwrap_or_default();
            if !records.is_empty() {
                let what = format!("Found {}", records.iter().map(|r| r.what.as_str()).collect::<Vec<_>>().join("; "));
                let remove = records.into_iter().filter_map(|r| r.files).collect();
                security_event_removing(&mut guard, &cfg, &what, remove).await;
                started = Instant::now();
                connected = false;
                continue;
            }
            let fixed = tokio::task::spawn_blocking(extension::repair).await.unwrap_or_default();
            if !fixed.is_empty() {
                let what = format!("Another program changed Theames' extension in Teams ({}); Theames put it back", fixed.join(", "));
                security_event(&mut guard, &cfg, &what).await;
                started = Instant::now();
                connected = false;
                continue;
            }
        }
        // A debug port on any number, or a debug pipe, or another extension, however Teams was
        // started (macOS: checked every 2 s; Windows: every 10 s, its process query is slower).
        let flag_check = cfg!(target_os = "macos") || deep;
        let flagged = port_open(cfg.debug_port).await?
            || (flag_check && tokio::task::spawn_blocking(teams::debug_flag_running).await.unwrap_or(false));
        if flagged {
            security_event(&mut guard, &cfg, "Teams was started with a debugging port, which would let other programs control it").await;
            started = Instant::now();
            connected = false;
            continue;
        }
        let foreign_flag = if flag_check { tokio::task::spawn_blocking(teams::foreign_extension_flag).await.unwrap_or(None) } else { None };
        if let Some(what) = foreign_flag {
            security_event(&mut guard, &cfg, &what).await;
            started = Instant::now();
            connected = false;
            continue;
        }
        if !connected && chan.heard_from_within(10) {
            println!("[theames] the Theames extension is connected");
            connected = true;
        }
        // (once connected, silence is normal: a hidden Teams window slows its timers right down)
        if !connected && started.elapsed() > Duration::from_secs(45) && !guard.locked() {
            if restarts >= 2 {
                if restarts == 2 {
                    eprintln!("[theames] the Theames extension never connected after restarting Teams twice; giving up for this run");
                    restarts += 1;
                }
                continue;
            }
            println!("[theames] Teams is running without the Theames extension; restarting it with it");
            blocking(teams::restart, &cfg).await??;
            restarts += 1;
            started = Instant::now();
        }
    }
}

/// The first time Theames is up and running in Teams, say thanks (once, ever).
pub async fn maybe_welcome() {
    if !WELCOME_PENDING.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if let Some(shared) = SHARED.get() {
        let mut cfg = shared.config.lock().await;
        if cfg.welcomed {
            return;
        }
        cfg.welcomed = true;
        cfg.save().ok();
    }
    println!("[theames] up and running in Teams; showing the welcome");
    // Alerts belong on the main thread, which is running the AppKit event loop.
    #[cfg(target_os = "macos")]
    dispatch2::DispatchQueue::main().exec_async(|| {
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            onboarding::welcome(mtm);
        }
    });
    #[cfg(windows)]
    std::thread::spawn(winshell::welcome);
}

/// The panel's "Uninstall Theames" (the pages have already taken themselves out, see `channel`):
/// undo Theames' system changes (macOS: icon, login item, session variable; the extension;
/// settings everywhere), tell the user, and quit.
pub async fn uninstall_now() {
    println!("[theames] uninstalling (from the panel)");
    #[cfg(any(target_os = "macos", windows))]
    {
        let _ = tokio::task::spawn_blocking(|| {
            if let Err(e) = uninstall::cleanup() {
                eprintln!("[theames] uninstall: {e}");
            }
            uninstall::notify_done();
            #[cfg(windows)]
            winshell::delete_exe_after_exit();
        })
        .await;
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = std::fs::remove_file(config::config_path());
    }
    std::process::exit(0);
}
