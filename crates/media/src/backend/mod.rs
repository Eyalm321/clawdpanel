//! Per-OS native player backends. The factory [`new_player`] hands the
//! controller a `Box<dyn Player>` wired to a channel it emits events on.
//!
//! Strategy B (per the design): keep the native-per-OS split. Linux is the
//! GStreamer `playbin` port (the static-DASH preroll invariants map 1:1),
//! Windows is the system's own `MediaPlayer`; every other OS is the unsupported
//! stub until its backend lands.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(any(target_os = "linux", windows)))]
mod stub;
#[cfg(windows)]
mod windows;
#[cfg(all(test, windows))]
mod windows_shapes;

#[cfg(target_os = "linux")]
pub use linux::new_player;
#[cfg(not(any(target_os = "linux", windows)))]
pub use stub::new_player;
#[cfg(windows)]
pub use self::windows::new_player;
