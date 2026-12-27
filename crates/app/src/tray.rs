//! The tray icon: builds it, hands clicks in its menu to the `Backend` callbacks
//! and keeps its check marks right. Everything here runs on the UI thread.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use clawdpanel_platform_shell as shell;
use clawdpanel_ui::{Backend, BarWindow};
use shell::tray::{Tray, TrayAction};
use slint::ComponentHandle;

/// The brand PNG. Not a template icon, so the colored square survives.
const ICON_PNG: &[u8] = include_bytes!("../../../build/linux/icon.png");
/// How often clicks in the menu are picked up: well under a human click cadence,
/// and cheap while nothing happens.
const POLL_EVERY: Duration = Duration::from_millis(120);

thread_local! {
    static TRAY: RefCell<Option<(Rc<Tray>, slint::Timer)>> = const { RefCell::new(None) };
}

/// Shows the tray icon and wires its menu. `monitors` is at least 1. Without a
/// tray host the app runs on with no icon.
pub fn start(
    w: &BarWindow,
    cfg: &clawdpanel_types::Config,
    monitors: usize,
    active_monitor: usize,
) {
    let accounts: Vec<String> = if cfg.accounts.is_empty() {
        vec!["main".to_string()]
    } else {
        cfg.accounts.iter().map(|a| a.name.clone()).collect()
    };
    let active_account = (cfg.active_account.max(0) as usize).min(accounts.len() - 1);
    let Some(tray) = Tray::new(
        ICON_PNG,
        env!("CARGO_PKG_VERSION"),
        &accounts,
        monitors,
        shell::autostart::is_start_on_login(),
        active_account,
        active_monitor,
    ) else {
        return;
    };
    let tray = Rc::new(tray);

    let backend = w.global::<Backend>();
    backend.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    // Holds no `Rc` of the tray: this callback lives as long as the bar, which
    // outlives `stop`.
    backend.on_toggle_startup(|| {
        let enabled = !shell::autostart::is_start_on_login();
        let exe = std::env::current_exe().unwrap_or_default();
        if let Err(e) = shell::autostart::set_start_on_login(enabled, &exe) {
            eprintln!("[tray] set start-on-login failed: {e}");
        }
        // What the system says now, not what the click asked for.
        with_tray(|tray| tray.set_startup_checked(shell::autostart::is_start_on_login()));
    });

    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, POLL_EVERY, {
        let weak = w.as_weak();
        let tray = tray.clone();
        move || {
            tray.pump();
            while let Some(action) = tray.poll_action() {
                let Some(bar) = weak.upgrade() else { break };
                let backend = bar.global::<Backend>();
                match action {
                    TrayAction::SetAccount(i) => {
                        // The click flipped the mark, also on the only account.
                        tray.set_account_checked(i);
                        backend.invoke_set_active_account(i as i32);
                    }
                    TrayAction::SetMonitor(i) => backend.invoke_set_monitor(i as i32),
                    TrayAction::ToggleStartup => backend.invoke_toggle_startup(),
                    TrayAction::CheckForUpdates => backend.invoke_check_for_updates(),
                    TrayAction::OpenSettings => backend.invoke_open_settings(),
                    TrayAction::Quit => backend.invoke_quit(),
                }
            }
        }
    });
    TRAY.with(|cell| *cell.borrow_mut() = Some((tray, timer)));
}

/// Takes the icon away. Windows leaves it in the tray when the process just ends.
pub fn stop() {
    let Some((tray, timer)) = TRAY.with(|cell| cell.borrow_mut().take()) else {
        return;
    };
    drop(timer);
    // The icon goes with the last `Rc`. One held elsewhere, such as in a callback
    // of the bar, would leave it behind; the docking test quits from the tray and
    // fails on this.
    debug_assert_eq!(Rc::strong_count(&tray), 1, "the tray icon is still held at quit");
}

/// Marks account `index` as the active one.
pub fn set_account_checked(index: usize) {
    with_tray(|tray| tray.set_account_checked(index));
}

/// Marks monitor `index` as the one the bar is on.
pub fn set_monitor_checked(index: usize) {
    with_tray(|tray| tray.set_monitor_checked(index));
}

fn with_tray(f: impl FnOnce(&Tray)) {
    TRAY.with(|cell| {
        if let Some((tray, _)) = cell.borrow().as_ref() {
            f(tray);
        }
    });
}
