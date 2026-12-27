//! Windows monitor list: `EnumDisplayMonitors` + `GetMonitorInfoW` +
//! `GetDpiForMonitor`. Port of the Go `internal/platform/monitor_windows.go`.

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    MDT_EFFECTIVE_DPI,
};
use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

use crate::MonitorInfo;

/// Asks Windows for real pixels on every monitor. winit does this too, but only
/// when the event loop is created; a monitor list read before that would hold
/// scaled numbers.
pub fn init_process() {
    // Fails when it is already set, which is fine.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Full details of one monitor, or `None` once it is gone.
pub(crate) fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFOEXW> {
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(monitor, &mut info as *mut _ as *mut MONITORINFO) };
    (ok != 0).then_some(info)
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
    let list = &mut *(out as *mut Vec<MonitorInfo>);
    if let Some(info) = monitor_info(monitor) {
        let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = if dpi_x == 0 { 1.0 } else { dpi_x as f64 / 96.0 };
        let rc = info.monitorInfo.rcMonitor;
        let (width, height) = (rc.right - rc.left, rc.bottom - rc.top);
        let name_len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
        list.push(MonitorInfo {
            index: list.len() as i32,
            left: rc.left,
            top: rc.top,
            width: (width as f64 / scale) as i32,
            height: (height as f64 / scale) as i32,
            phys_width: width,
            dpi_scale: scale,
            is_primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            name: String::from_utf16_lossy(&info.szDevice[..name_len]),
            work_top_offset: 0,
            // An AppBar belongs to one monitor, so the top edge always works.
            dock_edge: "top".to_string(),
        });
    }
    1
}

/// Every monitor of the desktop, in the order Windows gives them. Empty only
/// while there is no desktop (a locked or switching session).
pub fn get_monitors() -> Vec<MonitorInfo> {
    let mut list: Vec<MonitorInfo> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(collect),
            &mut list as *mut Vec<MonitorInfo> as LPARAM,
        )
    };
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_the_real_monitors() {
        init_process();
        let monitors = get_monitors();
        assert_eq!(monitors.iter().filter(|m| m.is_primary).count(), 1);
        for m in &monitors {
            assert!(m.phys_width > 0 && m.height > 0 && m.dpi_scale >= 1.0, "{m:?}");
            assert!(m.name.starts_with(r"\\.\DISPLAY"), "{m:?}");
        }
    }
}
