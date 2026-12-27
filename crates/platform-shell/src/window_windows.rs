//! Windows window integration: the docked AppBar (`SHAppBarMessage`), the bar's
//! window styles, and the [`WindowOps`] the reveal machine drives. Port of the
//! Go `internal/platform/window_windows.go`.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateRectRgn, MonitorFromWindow, SetWindowRgn, MONITOR_DEFAULTTONULL,
};
use windows_sys::Win32::UI::Shell::{
    SHAppBarMessage, ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetCursorPos, GetForegroundWindow, GetShellWindow, GetWindowLongPtrW,
    GetWindowRect, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindowAsync,
    GWL_EXSTYLE, GWL_STYLE, HWND_TOPMOST, LWA_ALPHA, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_HIDE, SW_SHOWNOACTIVATE, WM_APP, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_LAYERED,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU,
    WS_THICKFRAME,
};

use crate::monitor_windows::monitor_info;
use crate::{width_px, MonitorInfo, WindowOps};

const FRAME_STYLES: u32 =
    WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU;

/// The message the shell sends about AppBar changes. The app polls
/// [`WinWindow::is_docked`] instead, so nothing listens for it.
const APPBAR_MESSAGE: u32 = WM_APP + 0x43;

/// The window that holds an AppBar registration (0 = none). One bar per process.
static APP_BAR: AtomicIsize = AtomicIsize::new(0);

/// `(left, top, width, height)` in physical pixels.
type Place = (i32, i32, i32, i32);

/// The bar's window. Cheap to [`Clone`]: the app keeps one for docking and hands
/// a clone to the reveal `Controller`.
#[derive(Clone)]
pub struct WinWindow {
    /// The `HWND`, kept as a number so the reveal thread can hold it too.
    hwnd: isize,
    /// Where the last dock put the bar.
    docked_at: Arc<Mutex<Option<Place>>>,
}

impl WinWindow {
    /// Binds to a window handle (resolved from the winit window by the caller).
    pub fn new(hwnd: isize) -> Self {
        WinWindow { hwnd, docked_at: Arc::new(Mutex::new(None)) }
    }

    fn hwnd(&self) -> HWND {
        self.hwnd as HWND
    }

    fn styles(&self) -> (u32, u32) {
        unsafe {
            (
                GetWindowLongPtrW(self.hwnd(), GWL_STYLE) as u32,
                GetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE) as u32,
            )
        }
    }

    /// Takes the frame off and makes the window a tool window: no taskbar button
    /// and no Alt+Tab entry. Without the frame styles Windows also stops
    /// enforcing its smallest window height, which is more than the bar's.
    pub fn apply_bar_styles(&self) {
        let (style, ex) = self.styles();
        unsafe {
            SetWindowLongPtrW(self.hwnd(), GWL_STYLE, (style & !FRAME_STYLES) as isize);
            SetWindowLongPtrW(
                self.hwnd(),
                GWL_EXSTYLE,
                ((ex | WS_EX_TOOLWINDOW | WS_EX_LAYERED) & !WS_EX_APPWINDOW) as isize,
            );
            // A layered window stays invisible until it has an opacity.
            SetLayeredWindowAttributes(self.hwnd(), 0, 255, LWA_ALPHA);
            SetWindowPos(
                self.hwnd(),
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        }
    }

    /// Whether the styles of [`WinWindow::apply_bar_styles`] are still on: winit
    /// writes its own set whenever one of its window flags changes.
    pub fn has_bar_styles(&self) -> bool {
        let (style, ex) = self.styles();
        style & FRAME_STYLES == 0
            && ex & (WS_EX_APPWINDOW | WS_EX_TOOLWINDOW | WS_EX_TOPMOST)
                == WS_EX_TOOLWINDOW | WS_EX_TOPMOST
    }

    /// Puts the bar on `mon`'s top edge at full width, above other windows. With
    /// `reserve` the shell keeps that strip free of other windows. Returns how
    /// far below the monitor's top the bar sits: 0, unless a taskbar or another
    /// AppBar already holds the edge.
    pub fn dock_to_monitor(&self, mon: &MonitorInfo, bar_height: i32, reserve: bool) -> i32 {
        self.remove_app_bar();
        let top = if reserve { self.register_app_bar(mon, bar_height) } else { mon.top };
        let width = width_px(mon);
        *self.docked_at.lock().unwrap() = Some((mon.left, top, width, bar_height));
        unsafe {
            SetWindowRgn(self.hwnd(), std::ptr::null_mut(), 1);
            SetWindowPos(
                self.hwnd(),
                HWND_TOPMOST,
                mon.left,
                top,
                width,
                bar_height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOSENDCHANGING,
            );
        }
        top - mon.top
    }

    /// Reserves the strip and returns the top the shell granted.
    fn register_app_bar(&self, mon: &MonitorInfo, bar_height: i32) -> i32 {
        let mut data = app_bar_data(self.hwnd());
        data.uCallbackMessage = APPBAR_MESSAGE;
        data.uEdge = ABE_TOP;
        data.rc = RECT {
            left: mon.left,
            top: mon.top,
            right: mon.left + width_px(mon),
            bottom: mon.top + bar_height,
        };
        unsafe {
            if SHAppBarMessage(ABM_NEW, &mut data) == 0 {
                return mon.top;
            }
            APP_BAR.store(self.hwnd, Ordering::SeqCst);
            // The shell moves the top below whatever holds the edge already.
            SHAppBarMessage(ABM_QUERYPOS, &mut data);
            data.rc.bottom = data.rc.top + bar_height;
            SHAppBarMessage(ABM_SETPOS, &mut data);
        }
        data.rc.top
    }

    /// Gives the reserved strip back.
    pub fn remove_app_bar(&self) {
        release_app_bar();
    }

    /// Whether the bar still sits where [`WinWindow::dock_to_monitor`] put it
    /// and, with `reserve`, the strip is still kept free. Both get lost when the
    /// shell restarts or the display setup changes.
    pub fn is_docked(&self, reserve: bool) -> bool {
        let Some(place) = *self.docked_at.lock().unwrap() else {
            return false;
        };
        self.window_rect() == place && (!reserve || self.work_top() >= Some(place.1 + place.3))
    }

    /// The top of the free area on the bar's monitor.
    fn work_top(&self) -> Option<i32> {
        let monitor = unsafe { MonitorFromWindow(self.hwnd(), MONITOR_DEFAULTTONULL) };
        monitor_info(monitor).map(|info| info.monitorInfo.rcWork.top)
    }
}

fn app_bar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: hwnd,
        ..Default::default()
    }
}

/// Gives the strip reserved by this process back to the desktop. The shell does
/// not notice by itself when the process ends, so call it on every way out.
pub fn release_app_bar() {
    let hwnd = APP_BAR.swap(0, Ordering::SeqCst);
    if hwnd != 0 {
        unsafe { SHAppBarMessage(ABM_REMOVE, &mut app_bar_data(hwnd as HWND)) };
    }
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

impl WindowOps for WinWindow {
    fn window_rect(&self) -> (i32, i32, i32, i32) {
        let mut r = RECT::default();
        unsafe { GetWindowRect(self.hwnd(), &mut r) };
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }

    fn move_to(&self, x: i32, y: i32) {
        // Async: the slide runs on its own thread and must not wait for the UI.
        unsafe {
            SetWindowPos(
                self.hwnd(),
                std::ptr::null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOSENDCHANGING | SWP_ASYNCWINDOWPOS,
            )
        };
    }

    /// Hides the top `top_clip` rows, so a bar that slides up does not show on a
    /// monitor above.
    fn clip_top(&self, width: i32, height: i32, top_clip: i32) {
        unsafe {
            // Windows owns the region after this call.
            let region = if top_clip <= 0 {
                std::ptr::null_mut()
            } else {
                CreateRectRgn(0, top_clip.min(height), width, height)
            };
            SetWindowRgn(self.hwnd(), region, 1);
        }
    }

    fn show(&self) {
        unsafe { ShowWindowAsync(self.hwnd(), SW_SHOWNOACTIVATE) };
    }

    fn hide(&self) {
        unsafe { ShowWindowAsync(self.hwnd(), SW_HIDE) };
    }

    fn set_click_through(&self, enabled: bool) {
        let (_, ex) = self.styles();
        let new = if enabled { ex | WS_EX_TRANSPARENT } else { ex & !WS_EX_TRANSPARENT };
        if new != ex {
            unsafe { SetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE, new as isize) };
        }
    }

    fn cursor_pos(&self) -> (i32, i32) {
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    }

    /// Whether a borderless window covers the bar's whole monitor. A maximized
    /// window keeps its caption, and the desktop itself is left out by class.
    fn full_screen_active(&self, mon: &MonitorInfo) -> bool {
        let front = unsafe { GetForegroundWindow() };
        if front.is_null() || front == self.hwnd() || front == unsafe { GetShellWindow() } {
            return false;
        }
        if matches!(class_name(front).as_str(), "WorkerW" | "Progman") {
            return false;
        }
        let style = unsafe { GetWindowLongPtrW(front, GWL_STYLE) } as u32;
        if style & WS_CAPTION == WS_CAPTION {
            return false;
        }
        let monitor = unsafe { MonitorFromWindow(front, MONITOR_DEFAULTTONULL) };
        let Some(info) = monitor_info(monitor) else {
            return false;
        };
        let full = info.monitorInfo.rcMonitor;
        if (full.left, full.top) != (mon.left, mon.top) {
            return false;
        }
        let mut r = RECT::default();
        unsafe { GetWindowRect(front, &mut r) };
        r.left <= full.left && r.top <= full.top && r.right >= full.right && r.bottom >= full.bottom
    }

    /// Whether the pointer is over the bar, or over the strip that stays at the
    /// screen edge while the bar is away. Read from the pointer itself: the
    /// hidden bar lets clicks through, so its window gets no mouse events.
    fn is_hovered(&self) -> bool {
        let (x, y) = self.cursor_pos();
        let (left, top, width, height) = self.window_rect();
        x >= left && x < left + width && y >= top && y < top + height
    }

    fn auto_hide_supported(&self) -> bool {
        true
    }
}
