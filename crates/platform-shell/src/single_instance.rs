//! Single-instance lock + reveal-ping IPC. Mirrors the Go Wails
//! `SingleInstanceOptions` / `OnSecondInstanceLaunch`: a second launch fails to
//! take the lock, pings the running instance (which re-reveals the bar) and
//! exits immediately, so we never end up with two bars / two tray icons.
//!
//! On Linux the lock *is* a bound abstract-namespace Unix socket: binding it
//! both reserves the name (it auto-frees when the process dies — no stale lock
//! files) and serves as the reveal-ping channel. A second instance fails to bind
//! (`AddrInUse`), connects, sends `reveal`, and exits.
//!
//! On Windows it is a named event, which is both the lock and the ping: the
//! system frees the name with the process, and a second instance sets the event.

/// Held by the first instance. The lock itself lasts until the process ends.
pub struct SingleInstance {
    _private: (),
}

#[cfg(target_os = "linux")]
pub fn acquire<F>(id: &str, on_reveal: F) -> std::io::Result<Option<SingleInstance>>
where
    F: Fn() + Send + 'static,
{
    use std::io::{Read, Write};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};

    let addr = SocketAddr::from_abstract_name(id.as_bytes())?;

    match UnixListener::bind_addr(&addr) {
        Ok(listener) => {
            // We are the first instance. Serve reveal pings until the process
            // exits (a daemon thread; the bound socket holds the lock).
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    match stream {
                        Ok(mut s) => {
                            let mut buf = [0u8; 16];
                            if let Ok(n) = s.read(&mut buf) {
                                if buf[..n].starts_with(b"reveal") {
                                    on_reveal();
                                }
                            }
                        }
                        Err(_) => continue,
                    }
                }
            });
            Ok(Some(SingleInstance { _private: () }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            // Another instance holds the lock — ping it to reveal, then signal
            // the caller to exit. Best-effort: if the connect/write races a
            // shutdown we still exit (the user can relaunch).
            if let Ok(mut stream) = UnixStream::connect_addr(&addr) {
                let _ = stream.write_all(b"reveal");
            }
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
pub fn acquire<F>(id: &str, on_reveal: F) -> std::io::Result<Option<SingleInstance>>
where
    F: Fn() + Send + 'static,
{
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, SetEvent, WaitForSingleObject, INFINITE,
    };

    // `Local` is the login session: every user who is signed in gets a bar.
    let name: Vec<u16> = format!("Local\\{id}").encode_utf16().chain([0]).collect();
    let (event, error) = unsafe {
        // Resets itself after each wait and starts unset.
        let event = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
        (event, GetLastError())
    };
    if event.is_null() {
        // It exists, but belongs to an instance that runs as administrator.
        if error == ERROR_ACCESS_DENIED {
            return Ok(None);
        }
        return Err(std::io::Error::from_raw_os_error(error as i32));
    }
    if error == ERROR_ALREADY_EXISTS {
        unsafe {
            SetEvent(event);
            CloseHandle(event);
        }
        return Ok(None);
    }
    // The handle stays open on purpose: it holds the lock until the process ends.
    let event = event as isize;
    std::thread::spawn(move || {
        while unsafe { WaitForSingleObject(event as HANDLE, INFINITE) } == WAIT_OBJECT_0 {
            on_reveal();
        }
    });
    Ok(Some(SingleInstance { _private: () }))
}

/// Fallback without a lock: acts as if always the first instance, so the app
/// still launches.
#[cfg(not(any(target_os = "linux", windows)))]
pub fn acquire<F>(_id: &str, _on_reveal: F) -> std::io::Result<Option<SingleInstance>>
where
    F: Fn() + Send + 'static,
{
    Ok(Some(SingleInstance { _private: () }))
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests {
    use super::acquire;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn a_second_instance_reveals_the_first_and_gets_no_lock() {
        let id = format!("com.clawdpanel.test-{}", std::process::id());
        let (tx, revealed) = channel();
        let first = acquire(&id, move || tx.send(()).unwrap()).unwrap();
        assert!(first.is_some());
        assert!(revealed.try_recv().is_err(), "nothing asked for the bar yet");

        for _ in 0..2 {
            let second = acquire(&id, || panic!("the second instance is never revealed")).unwrap();
            assert!(second.is_none());
            revealed.recv_timeout(Duration::from_secs(10)).unwrap();
        }

        let other = acquire(&format!("{id}-other"), || {}).unwrap();
        assert!(other.is_some(), "another id is another lock");
    }
}
