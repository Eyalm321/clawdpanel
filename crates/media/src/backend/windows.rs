//! Windows audio backend: `Windows.Media.Playback.MediaPlayer`, the player that is
//! part of Windows. It buffers, decodes AAC and reads HLS by itself; the live radio
//! comes from [`super::windows_live`].
//!
//! One worker thread owns the player and takes commands from a queue, so no call
//! blocks the controller while a stream opens. Every `play` gets a ticket: an open
//! that a newer `play` or `stop` replaced is dropped, and so is what Windows still
//! reports about an older track.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::mpsc;
use windows::core::HSTRING;
use windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
use windows::Media::Core::MediaSource;
use windows::Media::Playback::{IMediaPlaybackSource, MediaPlayer, MediaPlayerError};
use windows::Media::Streaming::Adaptive::{AdaptiveMediaSource, AdaptiveMediaSourceCreationStatus};

use super::windows_live::{self, LiveSource};
use crate::error::{Error, Result};
use crate::event::{Event, State};
use crate::player::Player;

/// How often the position is read while a track plays.
const POLL_EVERY: Duration = Duration::from_millis(100);
/// How often a stream that is being opened is looked at.
pub(super) const OPEN_POLL: Duration = Duration::from_millis(20);
/// A stream that is not open by then counts as failed.
pub(super) const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// A track whose position stands still this long counts as failed.
const STALL_TIMEOUT: Duration = Duration::from_secs(15);
/// Windows counts time in steps of 100 ns.
pub(super) const TICKS_PER_SECOND: f64 = 10_000_000.0;

enum Command {
    Play { url: String, ticket: u64 },
    Resume,
    Pause,
    Stop,
    Volume(f64),
    Seek(f64),
    Ended { ticket: u64 },
    Failed { ticket: u64, text: String },
    Close,
}

pub struct WindowsPlayer {
    commands: Sender<Command>,
    /// The ticket of the newest `play`; `stop` and `close` raise it too.
    latest: Arc<AtomicU64>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

pub fn new_player(events: mpsc::Sender<Event>) -> Result<Box<dyn Player>> {
    let (commands, queue) = channel();
    let latest = Arc::new(AtomicU64::new(0));
    let (ready, started) = channel();
    let worker = std::thread::Builder::new()
        .name("radio-player".into())
        .spawn({
            let (commands, latest) = (commands.clone(), latest.clone());
            move || match Worker::new(events, commands, latest) {
                Ok(worker) => {
                    let _ = ready.send(Ok(()));
                    worker.run(queue);
                }
                Err(e) => {
                    let _ = ready.send(Err(Error::new(format!("Windows media player: {e}"))));
                }
            }
        })
        .map_err(|e| Error::new(format!("spawn player thread: {e}")))?;
    started.recv().map_err(|_| Error::new("the player thread ended"))??;
    Ok(Box::new(WindowsPlayer { commands, latest, worker: Mutex::new(Some(worker)) }))
}

impl WindowsPlayer {
    fn send(&self, command: Command) -> Result<()> {
        self.commands.send(command).map_err(|_| Error::new("the player thread ended"))
    }

    fn next_ticket(&self) -> u64 {
        self.latest.fetch_add(1, Ordering::SeqCst) + 1
    }
}

impl Player for WindowsPlayer {
    fn play(&self, url: &str) -> Result<()> {
        let ticket = self.next_ticket();
        self.send(Command::Play { url: url.to_string(), ticket })
    }

    fn resume(&self) -> Result<()> {
        self.send(Command::Resume)
    }

    fn pause(&self) -> Result<()> {
        self.send(Command::Pause)
    }

    fn stop(&self) -> Result<()> {
        self.next_ticket();
        self.send(Command::Stop)
    }

    fn set_volume(&self, v: f64) -> Result<()> {
        self.send(Command::Volume(v.clamp(0.0, 1.0)))
    }

    fn seek(&self, seconds: f64) -> Result<()> {
        self.send(Command::Seek(seconds.max(0.0)))
    }

    fn close(&self) -> Result<()> {
        if let Some(worker) = self.worker.lock().take() {
            self.next_ticket();
            let _ = self.send(Command::Close);
            let _ = worker.join();
        }
        Ok(())
    }
}

impl Drop for WindowsPlayer {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nothing is loaded, or the track ended or failed.
    Idle,
    Playing,
    Paused,
}

struct Worker {
    player: MediaPlayer,
    events: mpsc::Sender<Event>,
    commands: Sender<Command>,
    latest: Arc<AtomicU64>,
    ticket: u64,
    phase: Phase,
    progress: Progress,
    /// The handlers of the current track, to be taken off again.
    handlers: Option<(i64, i64)>,
    /// What feeds the current track, if it is the live radio.
    live: Option<LiveSource>,
}

impl Worker {
    fn new(
        events: mpsc::Sender<Event>,
        commands: Sender<Command>,
        latest: Arc<AtomicU64>,
    ) -> windows::core::Result<Worker> {
        let player = MediaPlayer::new()?;
        player.SetAutoPlay(false)?;
        // Else the media keys and the volume flyout would work on the radio behind
        // the back of the controller.
        player.CommandManager()?.SetIsEnabled(false)?;
        Ok(Worker {
            player,
            events,
            commands,
            latest,
            ticket: 0,
            phase: Phase::Idle,
            progress: Progress::new(Instant::now()),
            handlers: None,
            live: None,
        })
    }

    fn run(mut self, queue: Receiver<Command>) {
        loop {
            let command = if self.phase == Phase::Playing {
                match queue.recv_timeout(POLL_EVERY) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match queue.recv() {
                    Ok(command) => Some(command),
                    Err(_) => break,
                }
            };
            let result = match command {
                Some(Command::Close) => break,
                Some(command) => self.handle(command),
                None => self.poll_position(),
            };
            if let Err(e) = result {
                self.fail(e.0);
            }
        }
        let _ = self.unload();
        let _ = self.player.Close();
    }

    fn handle(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Play { url, ticket } => self.play(&url, ticket)?,
            Command::Resume if self.phase == Phase::Paused => {
                self.player.Play()?;
                self.phase = Phase::Playing;
                self.progress.resumed(Instant::now());
                self.send(Event::state(State::Playing));
            }
            Command::Pause if self.phase == Phase::Playing => {
                self.player.Pause()?;
                self.phase = Phase::Paused;
                self.send(Event::state(State::Paused));
            }
            Command::Stop => {
                self.unload()?;
                self.send(Event::state(State::Idle));
            }
            Command::Volume(v) => self.player.SetVolume(v)?,
            Command::Seek(seconds) if self.phase != Phase::Idle => {
                // Best effort, as on Linux: some streams cannot seek.
                let to = TimeSpan { Duration: (seconds * TICKS_PER_SECOND) as i64 };
                let _ = self.player.PlaybackSession()?.SetPosition(to);
            }
            Command::Ended { ticket } if self.is_current(ticket) => {
                self.phase = Phase::Idle;
                self.send(Event::state(State::Ended));
            }
            Command::Failed { ticket, text } if self.is_current(ticket) => self.fail(text),
            _ => {}
        }
        Ok(())
    }

    /// Whether a report of Windows is about the track that is on.
    fn is_current(&self, ticket: u64) -> bool {
        ticket == self.ticket && self.phase != Phase::Idle
    }

    fn play(&mut self, url: &str, ticket: u64) -> Result<()> {
        if self.replaced(ticket) {
            return Ok(());
        }
        self.unload()?;
        self.send(Event::state(State::Loading));
        let Some((source, live)) = self.open(url, ticket)? else {
            return Ok(());
        };
        self.live = live;

        self.ticket = ticket;
        let commands = self.commands.clone();
        let ended = self.player.MediaEnded(&TypedEventHandler::new(move |_, _| {
            let _ = commands.send(Command::Ended { ticket });
            Ok(())
        }))?;
        let commands = self.commands.clone();
        let failed = self.player.MediaFailed(&TypedEventHandler::new(
            move |_, args: windows::core::Ref<windows::Media::Playback::MediaPlayerFailedEventArgs>| {
                let args = args.ok()?;
                let text = failure_text(
                    args.Error()?,
                    args.ExtendedErrorCode()?.0,
                    &args.ErrorMessage()?.to_string(),
                );
                let _ = commands.send(Command::Failed { ticket, text });
                Ok(())
            },
        ))?;
        self.handlers = Some((ended, failed));
        self.player.SetSource(&source)?;
        self.player.Play()?;
        self.phase = Phase::Playing;
        self.progress = Progress::new(Instant::now());
        Ok(())
    }

    /// Whether a newer `play`, `stop` or `close` came after this ticket.
    fn replaced(&self, ticket: u64) -> bool {
        self.latest.load(Ordering::SeqCst) != ticket
    }

    /// Opens `url`, or gives `None` when the ticket was replaced meanwhile.
    fn open(&self, url: &str, ticket: u64) -> Result<Option<(MediaSource, Option<LiveSource>)>> {
        if is_live_window(url) {
            let Some(live) = windows_live::open(url, || self.replaced(ticket))? else {
                return Ok(None);
            };
            let source = MediaSource::CreateFromMediaStreamSource(&live.source)?;
            return Ok(Some((source, Some(live))));
        }
        let uri = Uri::CreateUri(&HSTRING::from(url))?;
        if !is_manifest(url) {
            return Ok(Some((MediaSource::CreateFromUri(&uri)?, None)));
        }
        let opening = AdaptiveMediaSource::CreateFromUriAsync(&uri)?;
        let started = Instant::now();
        // 0 is `AsyncStatus::Started`; the crate does not export the type.
        while opening.Status()?.0 == 0 {
            if self.replaced(ticket) {
                let _ = opening.Cancel();
                return Ok(None);
            }
            if started.elapsed() >= OPEN_TIMEOUT {
                let _ = opening.Cancel();
                return Err(Error::new("the stream did not open in time"));
            }
            std::thread::sleep(OPEN_POLL);
        }
        let opened = opening.GetResults()?;
        let status = opened.Status()?;
        if status != AdaptiveMediaSourceCreationStatus::Success {
            let code = opened.ExtendedError().map(|e| e.0).unwrap_or_default();
            return Err(Error::new(format!(
                "Windows cannot open the stream: {} (0x{code:08X})",
                manifest_status(status)
            )));
        }
        let source = MediaSource::CreateFromAdaptiveMediaSource(&opened.MediaSource()?)?;
        Ok(Some((source, None)))
    }

    /// Takes the current track off the player.
    fn unload(&mut self) -> Result<()> {
        self.phase = Phase::Idle;
        if let Some((ended, failed)) = self.handlers.take() {
            self.player.RemoveMediaEnded(ended)?;
            self.player.RemoveMediaFailed(failed)?;
        }
        self.player.SetSource(None::<&IMediaPlaybackSource>)?;
        self.live = None;
        Ok(())
    }

    fn fail(&mut self, text: String) {
        log::warn!("[audio] {text}");
        let _ = self.unload();
        self.send(Event::error("", text));
    }

    fn poll_position(&mut self) -> Result<()> {
        let session = self.player.PlaybackSession()?;
        let position = session.Position()?.Duration;
        match self.progress.at(position, Instant::now()) {
            Progressed::NotYet => {}
            Progressed::Yes => {
                let mut event = Event::state(State::Playing);
                event.position = position as f64 / TICKS_PER_SECOND;
                event.duration = seconds_long(session.NaturalDuration()?.Duration);
                self.send(event);
            }
            Progressed::Stalled => self.fail("playback stalled: no audio".into()),
        }
        Ok(())
    }

    /// Queues an event for the controller; drops it if the queue is full.
    fn send(&self, event: Event) {
        if let Err(e) = self.events.try_send(event) {
            log::warn!("[audio] event dropped: {e}");
        }
    }
}

impl From<windows::core::Error> for Error {
    fn from(e: windows::core::Error) -> Self {
        Error::new(e.to_string())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Progressed {
    /// The position has not moved since the start.
    NotYet,
    Yes,
    Stalled,
}

/// Tells a track that plays from one that only says so, by its position.
struct Progress {
    position: i64,
    moved: bool,
    moved_at: Instant,
}

impl Progress {
    fn new(now: Instant) -> Self {
        Progress { position: 0, moved: false, moved_at: now }
    }

    /// The time spent paused does not count as standing still.
    fn resumed(&mut self, now: Instant) {
        self.moved_at = now;
    }

    fn at(&mut self, position: i64, now: Instant) -> Progressed {
        if position != self.position {
            self.position = position;
            self.moved = true;
            self.moved_at = now;
        } else if now.duration_since(self.moved_at) >= STALL_TIMEOUT {
            return Progressed::Stalled;
        }
        if self.moved { Progressed::Yes } else { Progressed::NotYet }
    }
}

/// A track's length in seconds. Windows gives the largest number for a stream
/// without an end, which is 0 here.
fn seconds_long(ticks: i64) -> f64 {
    if ticks == i64::MAX { 0.0 } else { ticks as f64 / TICKS_PER_SECOND }
}

fn path_of(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or_default()
}

/// Whether the URL is a live window of our own proxy.
fn is_live_window(url: &str) -> bool {
    path_of(url).ends_with("/dash")
}

/// Whether the URL is an HLS or DASH manifest, which Windows opens another way than a
/// plain audio file.
fn is_manifest(url: &str) -> bool {
    let path = path_of(url);
    path.ends_with("/hls/master") || path.ends_with(".mpd") || path.ends_with(".m3u8")
}

fn manifest_status(status: AdaptiveMediaSourceCreationStatus) -> &'static str {
    match status {
        AdaptiveMediaSourceCreationStatus::ManifestDownloadFailure => "manifest not loaded",
        AdaptiveMediaSourceCreationStatus::ManifestParseFailure => "manifest not readable",
        AdaptiveMediaSourceCreationStatus::UnsupportedManifestContentType => "unknown content type",
        AdaptiveMediaSourceCreationStatus::UnsupportedManifestVersion => "unknown manifest version",
        AdaptiveMediaSourceCreationStatus::UnsupportedManifestProfile => "unknown manifest profile",
        _ => "unknown failure",
    }
}

fn failure_text(error: MediaPlayerError, code: i32, message: &str) -> String {
    let kind = match error {
        MediaPlayerError::Aborted => "aborted",
        MediaPlayerError::NetworkError => "network error",
        MediaPlayerError::DecodingError => "decoding error",
        MediaPlayerError::SourceNotSupported => "source not supported",
        _ => "playback failed",
    };
    match message.trim() {
        "" => format!("{kind} (0x{code:08X})"),
        message => format!("{kind} (0x{code:08X}): {message}"),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::staticize::staticize_live_mpd;
    use axum::extract::Path;
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use windows::Media::Devices::{AudioDeviceRole, MediaDevice};

    const SECOND: i64 = TICKS_PER_SECOND as i64;

    #[test]
    fn a_track_plays_once_its_position_moves() {
        let start = Instant::now();
        let mut p = Progress::new(start);
        assert_eq!(p.at(0, start + Duration::from_secs(1)), Progressed::NotYet);
        assert_eq!(p.at(SECOND, start + Duration::from_secs(2)), Progressed::Yes);
        // A short halt to load more is not reported.
        assert_eq!(p.at(SECOND, start + Duration::from_secs(16)), Progressed::Yes);
        assert_eq!(p.at(SECOND, start + Duration::from_secs(17)), Progressed::Stalled);
    }

    #[test]
    fn a_track_that_never_moves_is_stalled() {
        let start = Instant::now();
        let mut p = Progress::new(start);
        assert_eq!(p.at(0, start + STALL_TIMEOUT - Duration::from_millis(1)), Progressed::NotYet);
        assert_eq!(p.at(0, start + STALL_TIMEOUT), Progressed::Stalled);
    }

    #[test]
    fn a_pause_does_not_count_as_a_stall() {
        let start = Instant::now();
        let mut p = Progress::new(start);
        p.at(SECOND, start);
        let later = start + Duration::from_secs(3600);
        p.resumed(later);
        assert_eq!(p.at(SECOND, later + Duration::from_secs(1)), Progressed::Yes);
    }

    #[test]
    fn a_stream_without_an_end_has_no_length() {
        assert_eq!(seconds_long(i64::MAX), 0.0);
        assert_eq!(seconds_long(3 * SECOND), 3.0);
    }

    #[test]
    fn manifests_are_told_from_files() {
        assert!(is_live_window("http://127.0.0.1:1/0a1b/dash?id=a"));
        for url in [
            "http://127.0.0.1:1/0a1b/hls/master?id=a",
            "https://example.com/a/index.m3u8",
            "https://example.com/a.mpd#t=1",
        ] {
            assert!(is_manifest(url) && !is_live_window(url), "{url}");
        }
        let file = "http://127.0.0.1:1/stream?id=a.mpd#/dash";
        assert!(!is_manifest(file) && !is_live_window(file));
    }

    /// A live manifest in YouTube's shape: a segment list, every segment with a
    /// header of its own, and times that count from the start of the stream.
    fn live_manifest() -> String {
        let times = r#"<S d="1000"/>"#.repeat(6);
        let segments: String =
            (1..=6).map(|i| format!(r#"<SegmentURL media="tone-{i}.mp4"/>"#)).collect();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:DASH:schema:MPD:2011" minBufferTime="PT1.500S" profiles="urn:mpeg:dash:profile:isoff-main:2011" type="dynamic" availabilityStartTime="2026-06-11T21:13:21" timeShiftBufferDepth="PT14400.000S" minimumUpdatePeriod="PT5.000S"><Period start="PT7518965.000S"><SegmentList presentationTimeOffset="7518965000" startNumber="1503782" timescale="1000"><SegmentTimeline>{times}</SegmentTimeline></SegmentList><AdaptationSet id="0" mimeType="audio/mp4" subsegmentAlignment="true"><Role schemeIdUri="urn:mpeg:DASH:role:2011" value="main"/><Representation id="140" codecs="mp4a.40.2" audioSamplingRate="44100" startWithSAP="1" bandwidth="64000"><AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="1"/><SegmentList>{segments}</SegmentList></Representation></AdaptationSet></Period></MPD>"#
        )
    }

    async fn file(Path(name): Path<String>) -> impl IntoResponse {
        println!("  asked for {name}");
        if name == "slow" {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        if name.starts_with("dash") {
            let mut body = staticize_live_mpd(&live_manifest()).unwrap();
            if name == "dash-with-a-hole" {
                body = body.replace("tone-4", "gone");
            }
            let kind = [(header::CONTENT_TYPE, "application/dash+xml")];
            return (StatusCode::OK, kind, body.into_bytes());
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata").join(&name);
        match std::fs::read(path) {
            Ok(body) => (StatusCode::OK, [(header::CONTENT_TYPE, "audio/mp4")], body),
            Err(_) => (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/plain")], Vec::new()),
        }
    }

    /// Serves the test files and gives the address.
    pub(in crate::backend) async fn serve() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/:name", get(file));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    /// Nothing plays without a sound device, and CI machines have none.
    fn has_sound_device(test: &str) -> bool {
        let device = MediaDevice::GetDefaultAudioRenderId(AudioDeviceRole::Default);
        let found = device.is_ok_and(|id| !id.is_empty());
        if !found {
            println!("NOT TESTED: {test} (this machine has no sound device)");
        }
        found
    }

    /// Plays `url` to its end and gives the last position and length.
    async fn play_to_the_end(url: &str) -> (f64, f64) {
        let (tx, mut rx) = mpsc::channel(1000);
        let player = new_player(tx).unwrap();
        player.set_volume(0.5).unwrap();
        player.play(url).unwrap();
        let mut last = (0.0, 0.0);
        loop {
            let event = tokio::time::timeout(Duration::from_secs(40), rx.recv())
                .await
                .unwrap_or_else(|_| panic!("{url}: no end, last at {last:?}"))
                .unwrap();
            match event.state {
                State::Playing => last = (event.position, event.duration),
                State::Ended => break,
                State::Error => panic!("{url}: {} after {last:?}", event.err),
                state => println!("  {}", state.as_str()),
            }
        }
        println!("  ended, last at {last:?}");
        player.close().unwrap();
        last
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn plays_a_file_to_its_end() {
        if !has_sound_device("plays_a_file_to_its_end") {
            return;
        }
        let (position, length) = play_to_the_end(&format!("{}/tone.m4a", serve().await)).await;
        assert!((2.5..3.5).contains(&length), "length {length}");
        assert!(position > 2.0, "position {position}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn plays_a_live_manifest() {
        if !has_sound_device("plays_a_live_manifest") {
            return;
        }
        let (position, _) = play_to_the_end(&format!("{}/dash", serve().await)).await;
        assert!(position > 4.0, "position {position}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_file_is_an_error() {
        let (tx, mut rx) = mpsc::channel(1000);
        let player = new_player(tx).unwrap();
        player.play(&format!("{}/none.m4a", serve().await)).unwrap();
        assert_eq!(rx.recv().await.unwrap().state, State::Loading);
        let event = tokio::time::timeout(Duration::from_secs(40), rx.recv()).await.unwrap().unwrap();
        assert_eq!(event.state, State::Error);
        println!("  {}", event.err);
    }
}
