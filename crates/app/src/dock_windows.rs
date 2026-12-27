//! Docks the bar on Windows and keeps it docked. Everything here runs on the UI
//! thread; the reveal machine has its own thread and its own handle.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clawdpanel_platform_shell as shell;
use clawdpanel_ui::{BarWindow, ClaudeBar};
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::WinitWindowAccessor;
use slint::ComponentHandle;

use crate::settings::UiState;
use crate::BAR_HEIGHT;

/// How often the dock is checked. The display setup and the shell can change at
/// any time, and either one drops the bar's place without telling it.
const CHECK_EVERY: Duration = Duration::from_millis(500);
/// Longest wait between two tries when docking again does not help, such as
/// while the shell is not running.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

struct Dock {
    win: shell::WinWindow,
    ctrl: shell::Controller,
    _run: shell::RunHandle,
    monitors: Vec<shell::MonitorInfo>,
    /// Width the bar was docked at, in physical pixels.
    width: i32,
    retry: Retry,
}

/// Decides when a bar that lost its place is docked again.
struct Retry {
    /// Set by the first bad check. One alone can be a bar that is sliding.
    suspect: bool,
    wait: Duration,
    not_before: Option<Instant>,
}

impl Retry {
    fn new() -> Self {
        Retry { suspect: false, wait: CHECK_EVERY, not_before: None }
    }

    /// Takes one check's result; true means dock again now.
    fn check(&mut self, docked: bool, now: Instant) -> bool {
        if docked {
            *self = Retry::new();
            return false;
        }
        if !std::mem::replace(&mut self.suspect, true) {
            return false;
        }
        if self.not_before.is_some_and(|t| now < t) {
            return false;
        }
        self.not_before = Some(now + self.wait);
        self.wait = (self.wait * 2).min(MAX_RETRY_WAIT);
        true
    }
}

struct App {
    bar: slint::Weak<BarWindow>,
    ui: Rc<UiState>,
    reveal_slot: Arc<Mutex<Option<shell::Controller>>>,
    dock: Option<Dock>,
    _timer: slint::Timer,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Docks the bar once the event loop has made its window, then watches it.
pub fn start(
    w: &BarWindow,
    ui: &Rc<UiState>,
    reveal_slot: &Arc<Mutex<Option<shell::Controller>>>,
) {
    // Closing the bar (Alt+F4) quits: hidden, it could not be brought back.
    w.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::KeepWindowShown
    });
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, CHECK_EVERY, || with_app(App::check));
    APP.with(|cell| {
        *cell.borrow_mut() = Some(App {
            bar: w.as_weak(),
            ui: ui.clone(),
            reveal_slot: reveal_slot.clone(),
            dock: None,
            _timer: timer,
        })
    });
    let _ = slint::invoke_from_event_loop(|| with_app(App::check));
}

/// Docks again after the monitor or the pin changed in the config.
pub fn redock() {
    with_app(App::dock);
}

/// Stops the reveal machine and gives the reserved space back.
pub fn shutdown() {
    APP.with(|cell| cell.borrow_mut().take());
    shell::release_app_bar();
}

/// Skips the call when one is already running: moving a window can bring the
/// event loop back in here, and the next check catches up.
fn with_app(f: impl FnOnce(&mut App)) {
    APP.with(|cell| {
        if let Ok(mut app) = cell.try_borrow_mut() {
            if let Some(app) = app.as_mut() {
                f(app);
            }
        }
    });
}

fn window_handle(bar: &BarWindow) -> Option<isize> {
    bar.window()
        .with_winit_window(|win| match win.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        })
        .flatten()
}

impl App {
    fn check(&mut self) {
        let pinned = self.ui.cfg.borrow().pinned;
        let Some(dock) = self.dock.as_mut() else {
            self.dock();
            return;
        };
        let monitors = shell::get_monitors();
        if !monitors.is_empty() && monitors != dock.monitors {
            self.dock();
            return;
        }
        // Away from the edge on purpose while it is collapsed.
        let docked =
            dock.win.has_bar_styles() && (!dock.ctrl.expanded() || dock.win.is_docked(pinned));
        let width = dock.width;
        if dock.retry.check(docked, Instant::now()) {
            self.dock();
        } else {
            self.fit_content(width);
        }
    }

    /// Lays the bar's content out over the docked width. The scale follows a
    /// monitor change a moment later, so every check looks at it again.
    fn fit_content(&self, width: i32) {
        let Some(bar) = self.bar.upgrade() else { return };
        let logical = width as f32 / bar.window().scale_factor();
        if (bar.get_window_width() - logical).abs() > 0.5 {
            bar.set_window_width(logical);
        }
    }

    fn dock(&mut self) {
        let Some(bar) = self.bar.upgrade() else { return };
        let (index, pinned, click_through) = {
            let cfg = self.ui.cfg.borrow();
            (cfg.monitor.max(0) as usize, cfg.pinned, cfg.click_through)
        };
        let monitors = shell::get_monitors();
        // A monitor that is unplugged keeps its place in the config.
        let shown = if index < monitors.len() { index } else { 0 };
        let Some(mut mon) = monitors.get(shown).cloned() else { return };

        if self.dock.is_none() {
            let Some(hwnd) = window_handle(&bar) else { return };
            let win = shell::WinWindow::new(hwnd);
            let ctrl = shell::Controller::new(Box::new(win.clone()));
            *self.reveal_slot.lock().unwrap() = Some(ctrl.clone());
            self.dock = Some(Dock {
                _run: ctrl.spawn_run(),
                win,
                ctrl,
                monitors: Vec::new(),
                width: 0,
                retry: Retry::new(),
            });
        }
        let Some(dock) = self.dock.as_mut() else { return };

        let height = shell::bar_height_px(&mon, BAR_HEIGHT);
        dock.ctrl.cancel_slide();
        dock.win.apply_bar_styles();
        mon.work_top_offset = dock.win.dock_to_monitor(&mon, height, pinned);
        dock.width = shell::width_px(&mon);
        // One line per dock, so a bar that keeps docking again shows in the log.
        eprintln!("[dock] monitor {shown}, {} x {height}, pinned: {pinned}", dock.width);
        dock.ctrl.configure(mon, height, pinned, click_through);
        dock.ctrl.init();

        let state = bar.global::<ClaudeBar>();
        state.set_monitors_count(monitors.len() as i32);
        state.set_monitor_label(format!("{}", shown + 1).into());
        dock.monitors = monitors;
        let width = dock.width;
        self.fit_content(width);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docks_again_on_the_second_bad_check_and_backs_off() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut retry = Retry::new();
        assert!(!retry.check(false, at(0)), "one bad check can be a slide");
        assert!(retry.check(false, at(500)));
        assert!(!retry.check(false, at(900)), "waits 500 ms after the first try");
        assert!(retry.check(false, at(1000)));
        assert!(!retry.check(false, at(1900)), "then twice as long");
        assert!(retry.check(false, at(2000)));
        assert!(!retry.check(true, at(2500)));
        assert!(!retry.check(false, at(3000)), "a good check starts over");
        assert!(retry.check(false, at(3500)));
    }

    #[test]
    fn never_waits_longer_than_the_limit() {
        let mut now = Instant::now();
        let mut retry = Retry::new();
        retry.check(false, now);
        for _ in 0..20 {
            assert!(retry.check(false, now));
            now += MAX_RETRY_WAIT;
        }
    }
}
