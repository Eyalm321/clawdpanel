//! Starts the real app on Windows and checks, from the outside, that the bar is
//! docked: its place, size and styles, and the space the shell reserves for it
//! while it runs and after it quits. Needs a desktop session with the Windows
//! shell running (the hosted Windows CI runners have one).
#![cfg(windows)]

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// The bar's height at 100% scaling.
const BAR_HEIGHT: i32 = 28;
const START_TIMEOUT: Duration = Duration::from_secs(30);

struct App {
    child: Child,
    home: PathBuf,
}

impl App {
    /// Starts the bar with an empty home, so no real config or login is read.
    fn start(name: &str, pinned: bool) -> App {
        let home = std::env::temp_dir().join(format!("clawdpanel-{name}-{}", std::process::id()));
        let config = home.join("ClawdPanel");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.json"),
            format!(r#"{{"pinned":{pinned},"features":{{"radio":false}}}}"#),
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_clawdpanel"))
            .env("APPDATA", &home)
            .env("USERPROFILE", &home)
            // The hosted runners have no OpenGL driver.
            .env("SLINT_BACKEND", "winit-software")
            .spawn()
            .unwrap();
        App { child, home }
    }

    fn bar(&self) -> Option<HWND> {
        find_bar(self.child.id())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn find_bar(pid: u32) -> Option<HWND> {
    struct Search {
        pid: u32,
        found: HWND,
    }
    unsafe extern "system" fn visit(hwnd: HWND, param: LPARAM) -> i32 {
        let search = &mut *(param as *mut Search);
        let mut owner = 0u32;
        GetWindowThreadProcessId(hwnd, &mut owner);
        let mut title = [0u16; 64];
        let n = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        let title = String::from_utf16_lossy(&title[..n.max(0) as usize]);
        if owner == search.pid && title == "ClawdPanel" && IsWindowVisible(hwnd) != 0 {
            search.found = hwnd;
            return 0;
        }
        1
    }
    let mut search = Search { pid, found: std::ptr::null_mut() };
    unsafe { EnumWindows(Some(visit), &mut search as *mut Search as LPARAM) };
    (!search.found.is_null()).then_some(search.found)
}

type Edges = (i32, i32, i32, i32);

fn edges(r: RECT) -> Edges {
    (r.left, r.top, r.right, r.bottom)
}

/// The primary monitor's full and free (work) area.
fn primary() -> (Edges, Edges) {
    unsafe {
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        assert_ne!(GetMonitorInfoW(monitor, &mut info), 0);
        (edges(info.rcMonitor), edges(info.rcWork))
    }
}

fn rect_of(hwnd: HWND) -> Edges {
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe { GetWindowRect(hwnd, &mut r) };
    edges(r)
}

fn client_height(hwnd: HWND) -> i32 {
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe { GetClientRect(hwnd, &mut r) };
    r.bottom
}

fn wait_for(what: &str, mut state: impl FnMut() -> (bool, String)) {
    let start = Instant::now();
    loop {
        let (ok, seen) = state();
        if ok {
            println!("{what}: {seen}");
            return;
        }
        assert!(start.elapsed() < START_TIMEOUT, "{what}: not reached, last seen {seen}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// One test, so two bars never share the screen.
#[test]
fn bar_docks_reserves_its_space_and_gives_it_back() {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let (screen, free_before) = primary();
    println!("screen {screen:?}, free before {free_before:?}");

    // Pinned: on the top edge, as wide as the screen, with its space reserved.
    let mut app = App::start("pinned", true);
    wait_for("a bar window", || (app.bar().is_some(), format!("{:?}", app.bar())));
    let hwnd = app.bar().unwrap();
    let height = (BAR_HEIGHT as f64 * unsafe { GetDpiForWindow(hwnd) } as f64 / 96.0).round() as i32;
    let docked = (screen.0, free_before.1, screen.2, free_before.1 + height);
    wait_for("the bar on the top edge", || {
        let r = rect_of(hwnd);
        (r == docked, format!("{r:?}, want {docked:?}"))
    });
    wait_for("space reserved under the bar", || {
        let free = primary().1;
        (free.1 == docked.3, format!("{free:?}, want top {}", docked.3))
    });
    assert_eq!(client_height(hwnd), height, "a title bar or border takes part of the bar");
    let (style, ex) = unsafe {
        (GetWindowLongPtrW(hwnd, GWL_STYLE) as u32, GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32)
    };
    assert_ne!(ex & WS_EX_TOPMOST, 0, "the bar is not above other windows");
    assert_ne!(ex & WS_EX_TOOLWINDOW, 0, "the bar is in the Alt+Tab list");
    assert_eq!(ex & WS_EX_APPWINDOW, 0, "the bar has a taskbar button");
    assert_eq!(style & WS_THICKFRAME, 0, "the bar can be dragged to another size");

    // It stays there: usage updates and layout must not undo the docking.
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(rect_of(hwnd), docked, "the bar left its place");
    assert_eq!(primary().1 .1, docked.3, "the reserved space was lost");

    // Something moves it: it goes back.
    unsafe {
        SetWindowPos(hwnd, std::ptr::null_mut(), 200, 300, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE)
    };
    wait_for("the bar back after a move", || {
        let r = rect_of(hwnd);
        (r == docked, format!("{r:?}"))
    });

    // A second start leaves the screen to the bar that is there.
    let mut second = App::start("second", true);
    wait_for("the second start quit", || {
        assert!(second.bar().is_none(), "a second bar");
        let status = second.child.try_wait().unwrap();
        (status.is_some_and(|s| s.success()), format!("{status:?}"))
    });
    drop(second);
    assert_eq!(rect_of(hwnd), docked, "the bar left its place");
    assert_eq!(primary().1 .1, docked.3, "the reserved space changed");

    // Closing it quits the app and frees the space.
    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
    wait_for("the app quit", || {
        let status = app.child.try_wait().unwrap();
        (status.is_some(), format!("{status:?}"))
    });
    wait_for("the space given back", || {
        let free = primary().1;
        (free == free_before, format!("{free:?}"))
    });
    drop(app);

    // Unpinned: nothing reserved, slid away with the pointer elsewhere, back
    // when the pointer touches the top edge.
    let middle = ((screen.0 + screen.2) / 2, (screen.1 + screen.3) / 2);
    unsafe { SetCursorPos(middle.0, middle.1) };
    let app = App::start("unpinned", false);
    wait_for("a bar window", || (app.bar().is_some(), format!("{:?}", app.bar())));
    let hwnd = app.bar().unwrap();
    wait_for("the bar slid away", || {
        let r = rect_of(hwnd);
        (r.3 == screen.1 + 2 && r.0 == screen.0 && r.2 == screen.2, format!("{r:?}"))
    });
    assert_eq!(primary().1, free_before, "an unpinned bar reserves space");
    unsafe { SetCursorPos(middle.0, screen.1) };
    wait_for("the bar back at the pointer", || {
        let r = rect_of(hwnd);
        (r.1 == screen.1, format!("{r:?}"))
    });
}
