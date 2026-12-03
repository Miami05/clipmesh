//! clipmesh tray / menu-bar app: keeps the clipboard in sync with no Terminal.
//!
//! The engine (`core_app::engine`) does the work; this app shows its status
//! in the tray (green = syncing, grey = nobody), offers the menu (devices,
//! Pause, Also sync passwords, Start at login, Pair a new device..., Quit) and
//! a small window for pairing and forgetting devices.
//!
//! Quit, logout/shutdown (`RunEvent::Exit`) and sleep stop the engine with
//! `EngineHandle::shutdown`, which clears a received password first. Waking
//! starts it again. A second copy of the app only brings up the window of the
//! first (`--quit` asks the first to quit); the engine's device lock still
//! refuses `clipd sync` while the app runs.
//!
//! "Also sync passwords" asks for one confirmation before it turns on, shows
//! whether the connected device has it on too, and a password held back
//! because the other device does not accept passwords gives a short
//! notification (at most one a minute).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod lifecycle;
mod power;
mod status;

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use core_app::config;
use core_app::engine::{self, EngineHandle, Options, Status};
use core_app::pair::JoinTarget;
use lifecycle::{Lifecycle, Started};
use serde::Serialize;
use status::{
    CONFIRM_TEXT, CONFIRM_TITLE, NOTICE_GAP, RateLimit, StatusDto, held_back_holds, held_back_text,
    menu_text, notices, passwords_line, state_label,
};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;
use tokio::sync::watch;

const TRAY: &str = "main";
const GREEN: &[u8] = include_bytes!("../icons/tray-green.png");
const GREY: &[u8] = include_bytes!("../icons/tray-grey.png");
/// How long Quit/logout waits for the engine (clipboard wipe + clean close).
const STOP_LIMIT: Duration = Duration::from_secs(5);
/// Sleep gives an app only a moment.
const SLEEP_LIMIT: Duration = Duration::from_secs(2);
/// Pause between start attempts while another clipmesh holds the device.
const RETRY: Duration = Duration::from_secs(15);

/// The app's state: the running engine, if any.
struct AppState {
    dir: PathBuf,
    /// The running engine; halted while asleep or quitting. Starts and stops
    /// are serialized (sleep vs. wake/retry).
    life: Lifecycle<EngineHandle>,
    /// Why the engine is not running (e.g. "already running").
    start_error: Mutex<Option<String>>,
    /// The last change of "Also sync passwords" could not be saved (why).
    save_error: Mutex<Option<String>>,
    /// The last "Password not sent" text, shown in the menu and window too
    /// (the OS notification can be missed, or not shown at all).
    held_back: Mutex<Option<String>>,
    /// Pause, kept across a restart of the engine (sleep and wake).
    paused: Mutex<bool>,
    /// "Also sync passwords" as the engine had it after the user's last
    /// change, kept across a restart: an "off" that could not be saved must
    /// not turn back on when the engine re-reads the settings file.
    passwords: Mutex<Option<bool>>,
    /// Numbers the views (see [`StatusDto::seq`]).
    seq: AtomicU64,
    /// "Password not sent" notifications, at most one per [`NOTICE_GAP`]
    /// (kept across engine restarts).
    notices: Mutex<RateLimit>,
    /// The "turn passwords on?" question is on screen (never two at once).
    asking: Mutex<bool>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl AppState {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            life: Lifecycle::new(),
            start_error: Mutex::new(None),
            save_error: Mutex::new(None),
            held_back: Mutex::new(None),
            paused: Mutex::new(false),
            passwords: Mutex::new(None),
            seq: AtomicU64::new(0),
            notices: Mutex::new(RateLimit::new(NOTICE_GAP)),
            asking: Mutex::new(false),
        }
    }

    /// Options for the next start of the engine: Pause and the user's live
    /// passwords choice hold from its first moment (sleep/wake, the retry).
    /// Read inside the start's transition, so no setting change can fall
    /// between this snapshot and the new engine (see [`Self::toggle_pause`]).
    fn start_options(&self, base: Options) -> Options {
        Options {
            paused: *lock(&self.paused),
            passwords_off: *lock(&self.passwords) == Some(false),
            ..base
        }
    }

    /// Starts the engine (unless halted or running), with [`Self::start_options`].
    fn start(&self, base: Options) -> (Started<anyhow::Error>, Option<watch::Receiver<Status>>) {
        let mut status_rx = None;
        let started = self.life.start(|| {
            let opts = self.start_options(base);
            let (handle, rx) = engine::start(self.dir.clone(), opts)?;
            status_rx = Some(rx);
            anyhow::Ok(handle)
        });
        (started, status_rx)
    }

    /// Switches Pause. Applied to the running engine and remembered for the
    /// next start as one step, with no engine start or stop in between
    /// (Astra, review of 1b1eaf8: sleep/wake could otherwise replace the
    /// engine between the two, and the new engine would run unpaused). With
    /// no engine (asleep), only remembered: waking starts with it.
    fn toggle_pause(&self) {
        self.life.with_engine(|h| {
            let mut paused = lock(&self.paused);
            let on = !*paused;
            if let Some(h) = h {
                h.pause(on);
            }
            *paused = on;
        });
    }

    /// Changes "Also sync passwords" now (no question asked), remembers the
    /// outcome for restarts and for the notices. Like [`Self::toggle_pause`],
    /// one step with no engine start or stop in between. With no engine, an
    /// "off" is remembered (the next start begins with it off); an "on"
    /// needs the engine to save it and does nothing.
    fn set_passwords_now(&self, on: bool) {
        self.life.with_engine(|h| match h {
            Some(h) => {
                let r = h.set_passwords(on);
                *lock(&self.passwords) = Some(h.status().passwords);
                self.saved(r);
            }
            None if !on => {
                // Remembered for the next start, and saved so an app restart
                // keeps it off too.
                *lock(&self.passwords) = Some(false);
                let r = config::Settings { passwords: false }
                    .save(&self.dir)
                    .map_err(|e| {
                        e.context(
                            "passwords are off now, but the setting could not be saved                              (the next start may turn them on again)",
                        )
                    });
                self.saved(r);
            }
            None => {}
        });
    }

    /// What the tray and the window show, built from the latest state of
    /// everything (engine status, start error, notices) at this moment.
    fn view(&self) -> (Status, StatusDto) {
        // Numbered before reading: a view that read later never gets the
        // lower number.
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let s = self.status();
        let mut dto = StatusDto::new(&s, self.start_error().as_deref(), self.notices(&s));
        dto.seq = seq;
        (s, dto)
    }

    fn handle(&self) -> Result<EngineHandle, String> {
        self.life
            .get()
            .ok_or_else(|| "clipmesh is not running".to_owned())
    }

    fn status(&self) -> Status {
        self.life.get().map(|h| h.status()).unwrap_or_default()
    }

    fn start_error(&self) -> Option<String> {
        lock(&self.start_error).clone()
    }

    fn notices(&self, s: &Status) -> Vec<String> {
        notices(
            s,
            lock(&self.save_error).as_deref(),
            lock(&self.held_back).as_deref(),
        )
    }

    /// Remembers how the last passwords change went (shown until the next).
    fn saved(&self, r: anyhow::Result<()>) {
        let e = r.err().map(|e| format!("{e:#}"));
        if let Some(e) = &e {
            eprintln!("{e}");
        }
        *lock(&self.save_error) = e;
    }
}

/// Starts the engine (unless halted or running); on failure tries again later.
fn start_engine(app: &AppHandle) {
    let state = app.state::<AppState>();
    let (started, status_rx) = state.start(Options::app());
    // Outside the transition: redrawing may wait for the main thread.
    match started {
        Started::Skipped => {}
        Started::Yes => {
            *lock(&state.start_error) = None;
            if let Some(rx) = status_rx {
                tauri::async_runtime::spawn(forward_status(app.clone(), rx));
            }
        }
        Started::Failed(e) => {
            *lock(&state.start_error) = Some(format!("{e:#}"));
            refresh(app);
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(RETRY).await;
                start_engine(&app);
            });
        }
    }
}

/// Stops the engine (wiping a received password first). `halt`: stay stopped.
fn stop_engine(app: &AppHandle, limit: Duration, halt: bool) {
    app.state::<AppState>().life.stop(halt, |h| {
        if let Err(e) = h.shutdown(limit) {
            eprintln!("{e:#}");
        }
    });
}

/// Keeps the tray and the window up to date with the engine's status, and
/// tells the user when a copied password was held back.
async fn forward_status(app: AppHandle, mut rx: tokio::sync::watch::Receiver<Status>) {
    // Counted per engine run (a restarted engine counts from 0 again).
    let mut held_back = rx.borrow().passwords_held_back;
    loop {
        let s = rx.borrow_and_update().clone();
        let new_held_back = s.passwords_held_back != held_back;
        {
            let state = app.state::<AppState>();
            let mut text = lock(&state.held_back);
            if new_held_back {
                held_back = s.passwords_held_back;
                *text = Some(held_back_text(s.held_back_by.as_deref()));
            } else if text.is_some() && !held_back_holds(&s) {
                *text = None;
            }
        }
        refresh(&app);
        if new_held_back {
            notify_held_back(&app, s.held_back_by.as_deref());
        }
        if rx.changed().await.is_err() {
            break;
        }
    }
}

/// "Password not sent: <device> does not accept passwords", rate-limited.
fn notify_held_back(app: &AppHandle, device: Option<&str>) {
    let allowed = lock(&app.state::<AppState>().notices).allow(Instant::now());
    if !allowed {
        return;
    }
    let r = app
        .notification()
        .builder()
        .title("clipmesh")
        .body(held_back_text(device))
        .show();
    if let Err(e) = r {
        eprintln!("cannot show a notification: {e}");
    }
}

/// Turns "Also sync passwords" on (after one confirmation) or off (at once).
/// Used by the menu and the window. Redraws either way, so a tick the menu
/// set by itself goes back when the answer is no.
fn request_passwords(app: &AppHandle, on: bool) {
    let state = app.state::<AppState>();
    if !on {
        // Off applies at once even if it cannot be saved; then the menu and
        // the window say so. With no engine (stopping for sleep) it is
        // remembered and applied at the next start: off fails closed.
        state.set_passwords_now(false);
        refresh(app);
        return;
    }
    if state.handle().is_err() {
        refresh(app); // not running (e.g. "already running"): nothing to change
        return;
    }
    // Until confirmed, the menu and the window keep showing "off".
    refresh(app);
    {
        let mut asking = lock(&state.asking);
        if *asking {
            return;
        }
        *asking = true;
    }
    let app = app.clone();
    app.dialog()
        .message(CONFIRM_TEXT)
        .title(CONFIRM_TITLE)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Turn on".to_owned(),
            "Cancel".to_owned(),
        ))
        .show({
            let app = app.clone();
            move |yes| {
                let state = app.state::<AppState>();
                *lock(&state.asking) = false;
                // Fetched again: the engine may have restarted meanwhile
                // (sleep and wake).
                if yes {
                    state.set_passwords_now(true);
                }
                refresh(&app);
            }
        });
}

/// Redraws the tray and the window. Every change (engine status, a save
/// error, a notice, a start error) asks for this; the drawing itself runs on
/// the main thread, one at a time, and reads the state as it is then. So the
/// last drawing always shows the latest state: a status redraw that was under
/// way cannot paint over a newer "Not saved" notice (Fable, 2d.3 review).
fn refresh(app: &AppHandle) {
    let a = app.clone();
    if let Err(e) = app.run_on_main_thread(move || draw(&a)) {
        eprintln!("cannot redraw: {e}");
    }
}

/// Draws the latest state (main thread only, see [`refresh`]).
fn draw(app: &AppHandle) {
    let state = app.state::<AppState>();
    let (s, dto) = state.view();
    let s = &s;
    if let Some(tray) = app.tray_by_id(TRAY) {
        let icon = if s.connected.is_some() { GREEN } else { GREY };
        if let Ok(img) = Image::from_bytes(icon) {
            let _ = tray.set_icon(Some(img));
        }
        let _ = tray.set_tooltip(Some(format!("clipmesh - {}", dto.headline)));
        match build_menu(app, s, &dto.headline, &dto.notices) {
            Ok(menu) => {
                let _ = tray.set_menu(Some(menu));
            }
            Err(e) => eprintln!("cannot build the menu: {e}"),
        }
    }
    let _ = app.emit("status", dto);
}

fn build_menu(
    app: &AppHandle,
    s: &Status,
    headline: &str,
    notices: &[String],
) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    menu.append(&MenuItem::with_id(
        app,
        "headline",
        menu_text(headline),
        false,
        None::<&str>,
    )?)?;
    for (i, n) in notices.iter().enumerate() {
        menu.append(&MenuItem::with_id(
            app,
            format!("notice:{i}"),
            menu_text(&format!("\u{26a0} {n}")),
            false,
            None::<&str>,
        )?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    if s.devices.is_empty() {
        menu.append(&MenuItem::with_id(
            app,
            "nodevices",
            "No devices yet",
            false,
            None::<&str>,
        )?)?;
    }
    for d in &s.devices {
        let line = format!("{}  -  {}", d.name, state_label(d.state));
        menu.append(&MenuItem::with_id(
            app,
            format!("device:{}", d.id),
            menu_text(&line),
            false,
            None::<&str>,
        )?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    let running = app.state::<AppState>().handle().is_ok();
    menu.append(&CheckMenuItem::with_id(
        app,
        "pause",
        "Pause",
        running,
        s.paused,
        None::<&str>,
    )?)?;
    menu.append(&CheckMenuItem::with_id(
        app,
        "passwords",
        "Also sync passwords",
        running,
        s.passwords,
        None::<&str>,
    )?)?;
    if let Some((line, warn)) = passwords_line(s) {
        let line = if warn {
            format!("\u{26a0} {line}")
        } else {
            line
        };
        menu.append(&MenuItem::with_id(
            app,
            "passwords-state",
            menu_text(&line),
            false,
            None::<&str>,
        )?)?;
    }
    let autostart = app.autolaunch().is_enabled().unwrap_or(false);
    menu.append(&CheckMenuItem::with_id(
        app,
        "autostart",
        "Start at login",
        true,
        autostart,
        None::<&str>,
    )?)?;
    menu.append(&MenuItem::with_id(
        app,
        "pair",
        "Pair a new device…",
        true,
        None::<&str>,
    )?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?)?;
    Ok(menu)
}

fn on_menu(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    match id {
        "pause" => state.toggle_pause(),
        "passwords" => {
            // No engine (stopping for sleep): the item was enabled, so it was
            // a click on a ticked or unticked item; only "off" can apply then.
            let on = state
                .handle()
                .map(|h| !h.status().passwords)
                .unwrap_or(false);
            request_passwords(app, on);
        }
        "autostart" => {
            let auto = app.autolaunch();
            let r = if auto.is_enabled().unwrap_or(false) {
                auto.disable()
            } else {
                auto.enable()
            };
            if let Err(e) = r {
                eprintln!("cannot change Start at login: {e}");
            }
            refresh(app);
        }
        "pair" => show_window(app),
        "quit" => quit(app),
        _ => {}
    }
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn quit(app: &AppHandle) {
    stop_engine(app, STOP_LIMIT, true);
    app.exit(0);
}

// ---- commands for the window (ui/app.js) ----

#[tauri::command]
fn status(state: tauri::State<'_, AppState>) -> StatusDto {
    state.view().1
}

#[derive(Serialize)]
struct CodeDto {
    pin: String,
    code: String,
}

/// Shows a new code. The outcome arrives with the `status` event.
#[tauri::command]
async fn show_code(state: tauri::State<'_, AppState>) -> Result<CodeDto, String> {
    let h = state.handle()?;
    let pairing = h.pair_host().await.map_err(|e| format!("{e:#}"))?;
    Ok(CodeDto {
        pin: pairing.pin,
        code: pairing.code.to_string(),
    })
}

/// Types a code shown on another device. `code`: its connection code, only
/// needed when it is not on the same network.
#[tauri::command]
async fn enter_code(
    state: tauri::State<'_, AppState>,
    pin: String,
    code: Option<String>,
) -> Result<String, String> {
    let h = state.handle()?;
    let target = match code.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => JoinTarget::Device(
            c.parse()
                .map_err(|_| "that connection code is not valid".to_owned())?,
        ),
        None => JoinTarget::Search,
    };
    let peer = h
        .pair_join(target, &pin)
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(peer.name)
}

/// The window's "Also sync passwords" switch (on asks first, see
/// [`request_passwords`]).
#[tauri::command]
fn set_passwords(app: AppHandle, on: bool) {
    request_passwords(&app, on);
}

#[tauri::command]
fn cancel_pairing(state: tauri::State<'_, AppState>) {
    if let Ok(h) = state.handle() {
        h.cancel_pairing();
    }
}

#[tauri::command]
fn forget(state: tauri::State<'_, AppState>, id: String) -> Result<(), String> {
    let id = id.parse().map_err(|_| "unknown device".to_owned())?;
    state
        .handle()?
        .forget(id)
        .map(|_| ())
        .map_err(|e| format!("{e:#}"))
}

fn main() {
    let dir = match config::dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    };
    let app = tauri::Builder::default()
        // First: a second copy hands over to this one and exits.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|a| a == "--quit") {
                quit(app);
            } else {
                show_window(app);
            }
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::new(dir))
        .invoke_handler(tauri::generate_handler![
            status,
            show_code,
            enter_code,
            cancel_pairing,
            forget,
            set_passwords
        ])
        .setup(|app| {
            // Getting here means no other copy is running (the single-instance
            // plugin hands `--quit` to a running one and exits first). Then
            // there is nothing to quit: end before starting the engine, so no
            // device lock is taken.
            if std::env::args().skip(1).any(|a| a == "--quit") {
                eprintln!("clipmesh is not running");
                std::process::exit(0);
            }
            // Menu bar only: no Dock icon, no app menu.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let handle = app.handle().clone();
            let menu = build_menu(&handle, &Status::default(), "Starting...", &[])?;
            TrayIconBuilder::with_id(TRAY)
                .icon(Image::from_bytes(GREY)?)
                .tooltip("clipmesh")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
                .build(app)?;
            start_engine(&handle);
            let power_app = handle.clone();
            power::watch(move |sleeping| {
                if sleeping {
                    stop_engine(&power_app, SLEEP_LIMIT, true);
                } else {
                    power_app.state::<AppState>().life.resume();
                    start_engine(&power_app);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window only hides it; the app lives in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!());
    let app = match app {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: cannot start the app: {e}");
            std::process::exit(1);
        }
    };
    app.run(|app, event| match event {
        // The hidden window does not keep the app alive; only Quit ends it.
        RunEvent::ExitRequested {
            code: None, api, ..
        } => api.prevent_exit(),
        // Quit, logout or shutdown: clear a received password, close cleanly.
        RunEvent::Exit => stop_engine(app, STOP_LIMIT, true),
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No clipboard, no network lookups: only the engine's settings matter.
    fn test_options() -> Options {
        Options {
            sync: false,
            relay: false,
            discovery: false,
            beacon: None,
            ..Options::app()
        }
    }

    /// Fable, 2d.3 review (seen natively 2/2): when turning passwords off
    /// cannot be saved, the "Not saved" notice must be in the view at once
    /// (every view reads the latest state; the window drops older views by
    /// `seq`), and a restart (sleep/wake, the retry) must not turn passwords
    /// back on from the stale file nor run unpaused for a moment.
    #[test]
    fn a_failed_passwords_off_shows_at_once_and_holds_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("clipmesh-tray-pw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.txt");
        config::Settings { passwords: true }.save(&dir).unwrap();
        let state = AppState::new(dir.clone());
        let (started, _rx) = state.start(test_options());
        assert!(matches!(started, Started::Yes));
        assert!(state.view().0.passwords, "on from the file");
        // settings.txt cannot be written any more.
        std::fs::remove_file(&settings).unwrap();
        std::fs::create_dir_all(settings.join("blocked")).unwrap();
        state.set_passwords_now(false);
        let (s, dto) = state.view();
        assert!(!s.passwords, "off applies anyway");
        assert!(
            dto.notices.iter().any(|n| n.starts_with("Not saved")),
            "the notice is in the very next view: {:?}",
            dto.notices
        );
        assert!(state.view().1.seq > dto.seq, "views are numbered");
        // Restart while the file (readable again) still says on, paused.
        state
            .life
            .stop(false, |h| h.shutdown(Duration::from_secs(10)).unwrap());
        std::fs::remove_dir_all(&settings).unwrap();
        config::Settings { passwords: true }.save(&dir).unwrap();
        *lock(&state.paused) = true;
        let (started, _rx) = state.start(test_options());
        assert!(matches!(started, Started::Yes));
        let s = state.status();
        assert!(!s.passwords, "the user's off holds across the restart");
        assert!(s.paused, "paused from the first moment");
        state
            .life
            .stop(true, |h| h.shutdown(Duration::from_secs(10)).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Astra, review of 1b1eaf8: Pause and "passwords off" are applied and
    /// remembered as one step, also while the engine is stopped (asleep) or
    /// being stopped, so the next engine always starts with the user's last
    /// choice.
    #[test]
    fn settings_changed_around_a_restart_hold_in_the_new_engine() {
        let dir = std::env::temp_dir().join(format!("clipmesh-tray-life-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        config::Settings { passwords: true }.save(&dir).unwrap();
        let state = std::sync::Arc::new(AppState::new(dir.clone()));
        assert!(matches!(state.start(test_options()).0, Started::Yes));
        state.toggle_pause();
        assert!(state.status().paused, "applied to the running engine");
        // Sleep is stopping the engine (slowly) when the user unpauses and
        // turns passwords off: both wait for the stop, then are remembered.
        let (begun_tx, begun_rx) = std::sync::mpsc::channel();
        let sleeper = {
            let state = state.clone();
            std::thread::spawn(move || {
                state.life.stop(true, |h| {
                    begun_tx.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(300));
                    h.shutdown(Duration::from_secs(10)).unwrap();
                })
            })
        };
        begun_rx.recv().unwrap();
        state.toggle_pause();
        state.set_passwords_now(false);
        sleeper.join().unwrap();
        assert!(!*lock(&state.paused));
        assert_eq!(*lock(&state.passwords), Some(false));
        // Asleep: pause again; wake starts with both choices.
        state.toggle_pause();
        state.life.resume();
        assert!(matches!(state.start(test_options()).0, Started::Yes));
        let s = state.status();
        assert!(s.paused, "the pause made while asleep holds");
        assert!(!s.passwords, "the off made during the stop holds");
        state
            .life
            .stop(true, |h| h.shutdown(Duration::from_secs(10)).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
