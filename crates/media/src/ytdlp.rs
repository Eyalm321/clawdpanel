//! Ordinary (not live) videos, through yt-dlp. YouTube scrambles their addresses with
//! a script it changes often, and yt-dlp keeps up with that. The bar only uses a
//! yt-dlp that is already installed; it never installs, fetches or updates one.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, Semaphore};

use crate::address;
use crate::error::{Error, Result};

/// The error for an ordinary video when there is no yt-dlp. The bar shows it.
pub const ONLY_LIVE: &str = "only live streams play without yt-dlp";

const NAME: &str = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };
/// It takes about 5 s, and up to 25 s were seen.
const TIME_LIMIT: Duration = Duration::from_secs(45);
/// How long a run that nobody waits for may go on before it is ended by force.
const LAST_LIMIT: Duration = Duration::from_secs(120);
/// Who skips through ordinary videos starts a run with each.
static SLOTS: Semaphore = Semaphore::const_new(3);
/// An address is about 1 KB.
const MAX_OUTPUT: u64 = 64 * 1024;
/// Sound only. Windows gets AAC. GStreamer gets WebM: it cannot jump to another time in
/// the MP4 files of YouTube (they are fragmented, and `/stream` pushes them to it).
/// `https` leaves out playlists of segments, which `/stream` cannot serve.
const FORMAT: &str = if cfg!(windows) {
    "bestaudio[ext=m4a][protocol=https]/bestaudio[protocol=https]"
} else {
    "bestaudio[ext=webm][protocol=https]/bestaudio[protocol=https]"
};

/// Asks yt-dlp for the address of the sound of a video. Gives up once `unwanted` says
/// that nobody waits for the answer.
pub async fn audio_url(video_id: &str, unwanted: impl Fn() -> bool + Send + 'static) -> Result<String> {
    if !is_video_id(video_id) {
        return Err(Error::new("yt-dlp: not a video id"));
    }
    let program = find().ok_or_else(|| Error::new(ONLY_LIVE))?;
    let command = command(&program, video_id);
    let (tx, rx) = oneshot::channel();
    // Not on the runtime's own threads for such work: the runtime waits for those when
    // the bar quits.
    std::thread::spawn(move || {
        let _ = tx.send(run(command, TIME_LIMIT, &SLOTS, unwanted));
    });
    let output = rx.await.map_err(|_| Error::new("yt-dlp: no answer"))??;
    stream_address(&output).ok_or_else(|| Error::new("yt-dlp: the answer has no stream address"))
}

fn is_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Looks through PATH. A bar that the desktop started may lack the folder that pip
/// installs to, so that one comes last.
fn find() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let pip = if cfg!(unix) { std::env::var_os("HOME") } else { None };
    let pip = pip.map(|home| Path::new(&home).join(".local/bin"));
    find_in(std::env::split_paths(&path).chain(pip))
}

/// Skips relative folders: what they hold depends on where the bar was started.
fn find_in(folders: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    folders.filter(|folder| folder.is_absolute()).map(|folder| folder.join(NAME)).find(|file| is_program(file))
}

#[cfg(unix)]
fn is_program(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    file.metadata().is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_program(file: &Path) -> bool {
    file.is_file()
}

/// No shell is involved: every argument reaches yt-dlp as it is here.
fn command(program: &Path, video_id: &str) -> Command {
    let mut command = Command::new(program);
    command
        .args(["--ignore-config", "--no-playlist", "--no-warnings", "--socket-timeout", "10"])
        .args(["--format", FORMAT, "--print", "urls", "--"])
        .arg(format!("https://www.youtube.com/watch?v={video_id}"))
        .env("YTDLP_NO_PLUGINS", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// The output of `command`, if it ends well within `limit`. Otherwise its answer is
/// dropped, and it ends by itself. The wait for a slot has the same limit, on its own.
fn run(
    mut command: Command,
    limit: Duration,
    slots: &'static Semaphore,
    unwanted: impl Fn() -> bool,
) -> Result<String> {
    let replaced = || Error::new("yt-dlp: another video is wanted");
    let too_long = || Error::new("yt-dlp: took too long");
    let mut end = Instant::now() + limit;
    let slot = loop {
        if unwanted() {
            return Err(replaced());
        }
        if let Ok(slot) = slots.try_acquire() {
            break slot;
        }
        if Instant::now() >= end {
            return Err(too_long());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    end = Instant::now() + limit;
    let failed = |e: std::io::Error| Error::new(format!("yt-dlp: {e}"));
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().map_err(failed)?;
    let output = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = mpsc::channel();
    // On its own thread, which nobody waits for: the run may go on after the answer is
    // dropped, and a program that yt-dlp started may keep the pipe open even longer.
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let read = output.take(MAX_OUTPUT).read_to_end(&mut text);
        let _ = tx.send(read.map(|_| text));
    });

    let stopped = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break None,
            Ok(Some(status)) => break Some(Error::new(format!("yt-dlp: no address ({status})"))),
            Ok(None) if unwanted() => break Some(replaced()),
            Ok(None) if Instant::now() >= end => break Some(too_long()),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => break Some(failed(e)),
        }
    };
    if let Some(error) = stopped {
        std::thread::spawn(move || {
            let_end(child, LAST_LIMIT);
            drop(slot);
        });
        return Err(error);
    }
    let text = rx.recv_timeout(Duration::from_secs(1)).map_err(|_| Error::new("yt-dlp: no answer"))?;
    Ok(String::from_utf8_lossy(&text.map_err(failed)?).into_owned())
}

/// Waits until `child` ends. The packaged yt-dlp is a starter that unpacks the real
/// program into a temporary folder and removes it at the end. Ending the starter by
/// force leaves both behind, and the real program may run on, so that comes only after
/// `limit`, as the last resort.
fn let_end(mut child: Child, limit: Duration) {
    let end = Instant::now() + limit;
    while let Ok(None) = child.try_wait() {
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The one address in `output`, if it is one the proxy may fetch.
fn stream_address(output: &str) -> Option<String> {
    let mut lines = output.lines();
    match (lines.next(), lines.next()) {
        (Some(line), None) if address::is_stream(line) => Some(line.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_video_id_reaches_the_program() {
        for good in ["jNQXAC9IVRw", "-_-_-_-_-_-"] {
            assert!(is_video_id(good), "{good}");
        }
        for bad in ["", "jNQXAC9IVR", "jNQXAC9IVRw1", "jNQXAC9IVR ", "jNQXAC9IV&a", "jNQXAC9IVR\n", "jNQXAC9IVé"] {
            assert!(!is_video_id(bad), "{bad}");
        }
    }

    #[test]
    fn the_address_is_the_last_argument_behind_the_end_of_the_options() {
        let command = command(Path::new("/x/yt-dlp"), "-exec-exec-");
        let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(args[0], "--ignore-config");
        assert_eq!(args[args.len() - 2..], ["--", "https://www.youtube.com/watch?v=-exec-exec-"]);
    }

    #[test]
    fn asks_first_for_the_format_whose_timeline_the_player_can_use() {
        let command = command(Path::new("/x/yt-dlp"), "jNQXAC9IVRw");
        let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
        let format = args[args.iter().position(|arg| *arg == "--format").unwrap() + 1];
        let first = if cfg!(windows) { "bestaudio[ext=m4a]" } else { "bestaudio[ext=webm]" };
        assert!(format.starts_with(first), "{format}");
    }

    #[test]
    fn an_answer_is_one_address_of_the_stream_servers() {
        let good = "https://rr1---sn-abc.googlevideo.com/videoplayback?id=a";
        assert_eq!(stream_address(&format!("{good}\n")).as_deref(), Some(good));
        assert_eq!(stream_address(&format!("{good}\r\n")).as_deref(), Some(good));
        for bad in ["", "\n", "NA\n", "https://example.com/a\n", "http://127.0.0.1:1/a\n"] {
            assert_eq!(stream_address(bad), None, "{bad}");
        }
        assert_eq!(stream_address(&format!("{good}\n{good}\n")), None);
    }

    #[cfg(unix)]
    mod with_programs {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn shell(script: &str) -> Command {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            command
        }

        /// Slots of its own for each run, as the tests run side by side.
        fn slots() -> &'static Semaphore {
            Box::leak(Box::new(Semaphore::new(1)))
        }

        #[test]
        fn a_program_is_found_only_in_absolute_folders_and_only_if_it_can_run() {
            let root = std::env::temp_dir().join(format!("clawdpanel-ytdlp-{}", std::process::id()));
            let folder = |name: &str, mode: Option<u32>| {
                let folder = root.join(name);
                std::fs::create_dir_all(&folder).unwrap();
                if let Some(mode) = mode {
                    std::fs::write(folder.join(NAME), "").unwrap();
                    std::fs::set_permissions(folder.join(NAME), PermissionsExt::from_mode(mode)).unwrap();
                }
                folder
            };
            let (empty, plain) = (folder("empty", None), folder("plain", Some(0o644)));
            let (one, two) = (folder("one", Some(0o755)), folder("two", Some(0o755)));
            let is_folder = folder("is-folder", None);
            std::fs::create_dir_all(is_folder.join(NAME)).unwrap();

            let skipped = [PathBuf::new(), PathBuf::from("."), empty, plain, is_folder];
            assert_eq!(find_in(skipped.clone().into_iter()), None);
            assert_eq!(find_in(skipped.into_iter().chain([one.clone(), two])), Some(one.join(NAME)));
            std::fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn an_unwanted_run_cleans_up_and_the_next_one_waits_for_its_slot() {
            let one: &Semaphore = Box::leak(Box::new(Semaphore::new(1)));
            let folder = std::env::temp_dir().join(format!("clawdpanel-ytdlp-end-{}", std::process::id()));
            std::fs::create_dir_all(&folder).unwrap();
            // As the packaged yt-dlp: a starter that removes its folder at the end.
            let starter = shell(&format!("sleep 2; rmdir '{}'", folder.display()));
            let asked = Instant::now();
            let error = run(starter, TIME_LIMIT, one, || asked.elapsed() >= Duration::from_millis(100));
            assert!(error.unwrap_err().0.contains("another video"));
            assert!(asked.elapsed() < Duration::from_millis(1800), "waited for a run that nobody wants");
            assert!(folder.exists());

            let error = run(shell("echo a"), Duration::from_millis(100), one, || false).unwrap_err().0;
            assert!(error.contains("too long"), "{error}");
            assert_eq!(run(shell("echo a"), Duration::from_secs(10), one, || false).unwrap(), "a\n");
            assert!(!folder.exists(), "the run was stopped before it cleaned up");
        }

        #[test]
        fn the_wait_for_a_slot_takes_nothing_from_the_time_of_the_run() {
            let one: &Semaphore = Box::leak(Box::new(Semaphore::new(1)));
            let taken = one.try_acquire().unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(1));
                drop(taken);
            });
            let answer = run(shell("sleep 1; echo a"), Duration::from_millis(1700), one, || false);
            assert_eq!(answer.unwrap(), "a\n");
        }

        #[test]
        fn a_run_that_never_ends_is_ended_by_force() {
            let started = Instant::now();
            let_end(shell("exec sleep 20").spawn().unwrap(), Duration::from_millis(300));
            assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        }

        #[test]
        fn gives_the_output_of_a_run_that_ends_well() {
            assert_eq!(run(shell("echo a"), TIME_LIMIT, slots(), || false).unwrap(), "a\n");
            let error = run(shell("echo a; exit 3"), TIME_LIMIT, slots(), || false).unwrap_err().0;
            assert!(error.contains("no address"), "{error}");
        }

        #[test]
        fn gives_up_on_a_run_that_is_slow_unwanted_or_talks_too_much() {
            let started = Instant::now();
            let error = run(shell("sleep 5; echo a"), Duration::from_millis(200), slots(), || false).unwrap_err().0;
            assert!(error.contains("too long"), "{error}");
            for after in [0, 200] {
                let (asked, after) = (Instant::now(), Duration::from_millis(after));
                let error = run(shell("sleep 5; echo a"), TIME_LIMIT, slots(), || asked.elapsed() >= after).unwrap_err().0;
                assert!(error.contains("another video"), "{error}");
            }
            // Nobody reads on after the limit, so writing fails and ends the program.
            let error = run(shell("while echo aaaaaaaa; do :; done; exit 1"), TIME_LIMIT, slots(), || false).unwrap_err().0;
            assert!(error.contains("no address"), "{error}");
            assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        }
    }
}
