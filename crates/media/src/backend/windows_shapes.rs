//! Shows which stream shapes Windows plays. It only reports, never fails: the answer
//! picks the route of the live radio, and this file goes once it is picked.
//!
//! Every shape carries the same six tones. Two things are tried with each: the
//! player, which needs a sound device, and a decode to WAV, which needs none.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use parking_lot::Mutex;
use windows::core::{Interface, HSTRING};
use windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
use windows::Media::Core::{
    AudioStreamDescriptor, IMediaSource, MediaSource, MediaStreamSample, MediaStreamSource,
    MediaStreamSourceSampleRequestedEventArgs,
};
use windows::Media::Devices::{AudioDeviceRole, MediaDevice};
use windows::Media::MediaProperties::{
    AudioEncodingProperties, AudioEncodingQuality, MediaEncodingProfile,
};
use windows::Media::Playback::{MediaPlayer, MediaPlayerFailedEventArgs};
use windows::Media::Streaming::Adaptive::{AdaptiveMediaSource, AdaptiveMediaSourceCreationStatus};
use windows::Media::Transcoding::MediaTranscoder;
use windows::Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream};

const RATE: u32 = 44_100;
const SAMPLES_PER_FRAME: u64 = 1024;
const TONES: usize = 6;

/// How long a tone sequence of 6 s may take to open, to play or to decode.
const PATIENCE: Duration = Duration::from_secs(15);

/// Waits for a Windows operation, at most [`PATIENCE`].
macro_rules! finish {
    ($operation:expr) => {{
        let operation = $operation;
        let started = Instant::now();
        // 0 is `AsyncStatus::Started`; the crate does not export the type.
        while operation.Status()?.0 == 0 {
            if started.elapsed() > PATIENCE {
                return Ok("no answer in time".to_string());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        operation.GetResults()?
    }};
}

/// One segment, cut into what the shapes need.
struct Segment {
    whole: Vec<u8>,
    /// Where the `moof` starts; before it is the header, `ftyp` and `moov`.
    header: usize,
    /// The start time in the file, in samples.
    start: u64,
    frames: Vec<Vec<u8>>,
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(data[at..at + 4].try_into().unwrap())
}

/// The place of a box and its length, looked for in `data[from..to]`.
fn find(data: &[u8], mut from: usize, to: usize, kind: &[u8; 4]) -> (usize, usize) {
    while from < to {
        let size = u32_at(data, from) as usize;
        if &data[from + 4..from + 8] == kind {
            return (from, size);
        }
        from += size;
    }
    panic!("no {} box", String::from_utf8_lossy(kind));
}

fn segment(number: usize) -> Segment {
    let path = format!("{}/testdata/tone-{number}.mp4", env!("CARGO_MANIFEST_DIR"));
    let whole = std::fs::read(path).unwrap();
    let (moof, moof_size) = find(&whole, 0, whole.len(), b"moof");
    let (traf, traf_size) = find(&whole, moof + 8, moof + moof_size, b"traf");
    let (tfdt, _) = find(&whole, traf + 8, traf + traf_size, b"tfdt");
    let (trun, _) = find(&whole, traf + 8, traf + traf_size, b"trun");
    let start = u64::from_be_bytes(whole[tfdt + 12..tfdt + 20].try_into().unwrap());
    // The test files' `trun` holds a data offset and per frame a size, in the last
    // file after a duration.
    let entry = match u32_at(&whole, trun + 8) & 0xFF_FFFF {
        0x201 => 4,
        0x301 => 8,
        flags => panic!("trun flags {flags:x}"),
    };
    let count = u32_at(&whole, trun + 12) as usize;
    let mut at = moof + u32_at(&whole, trun + 16) as usize;
    let frames = (0..count)
        .map(|i| {
            let size = u32_at(&whole, trun + 16 + entry * (i + 1)) as usize;
            at += size;
            whole[at - size..at].to_vec()
        })
        .collect();
    Segment { header: moof, start, frames, whole }
}

impl Segment {
    fn length(&self) -> u64 {
        self.frames.len() as u64 * SAMPLES_PER_FRAME
    }

    /// Without the header, its time moved back by `earlier`.
    fn bare(&self, earlier: u64) -> Vec<u8> {
        let mut bare = self.whole[self.header..].to_vec();
        let end = bare.len();
        let (moof, moof_size) = find(&bare, 0, end, b"moof");
        let (traf, traf_size) = find(&bare, moof + 8, moof + moof_size, b"traf");
        let (tfdt, _) = find(&bare, traf + 8, traf + traf_size, b"tfdt");
        bare[tfdt + 12..tfdt + 20].copy_from_slice(&(self.start - earlier).to_be_bytes());
        bare
    }

    fn adts(&self) -> Vec<u8> {
        self.frames.iter().flat_map(|frame| adts_frame(frame)).collect()
    }
}

/// An AAC-LC frame, 44.1 kHz and mono, with its ADTS header.
fn adts_frame(frame: &[u8]) -> Vec<u8> {
    let size = frame.len() + 7;
    let mut out = vec![
        0xFF,
        0xF1,
        (1 << 6) | (4 << 2),
        (1 << 6) | (size >> 11) as u8,
        (size >> 3) as u8,
        ((size & 7) << 5) as u8 | 0x1F,
        0xFC,
    ];
    out.extend_from_slice(frame);
    out
}

struct Shape {
    name: &'static str,
    file: &'static str,
    /// Whether the segments keep their own header.
    whole: bool,
    /// Whether the times start at 0 and not hours into the stream.
    from_zero: bool,
}

const SHAPES: [Shape; 10] = [
    Shape { name: "number", file: "live.mpd", whole: false, from_zero: false },
    Shape { name: "number-whole", file: "live.mpd", whole: true, from_zero: false },
    Shape { name: "number-zero", file: "live.mpd", whole: false, from_zero: true },
    Shape { name: "time", file: "live.mpd", whole: false, from_zero: false },
    Shape { name: "time-zero", file: "live.mpd", whole: false, from_zero: true },
    Shape { name: "list", file: "live.mpd", whole: false, from_zero: false },
    Shape { name: "list-whole", file: "live.mpd", whole: true, from_zero: false },
    Shape { name: "list-zero", file: "live.mpd", whole: false, from_zero: true },
    Shape { name: "hls", file: "live.m3u8", whole: false, from_zero: false },
    Shape { name: "adts", file: "live.aac", whole: false, from_zero: false },
];

struct Served {
    segments: Vec<Segment>,
    /// The files each shape was asked for.
    asked: Mutex<HashMap<String, Vec<String>>>,
}

impl Served {
    fn manifest(&self, shape: &Shape) -> String {
        let base = if shape.from_zero { 0 } else { self.segments[0].start };
        let total: u64 = self.segments.iter().map(Segment::length).sum();
        let mut at = base;
        let times: String = self
            .segments
            .iter()
            .map(|s| {
                let entry = format!(r#"<S t="{at}" d="{}"/>"#, s.length());
                at += s.length();
                entry
            })
            .collect();
        let common = format!(r#"timescale="{RATE}" presentationTimeOffset="{base}""#);
        let (profile, list) = match shape.name.split('-').next().unwrap() {
            "number" => (
                "isoff-live",
                format!(
                    r#"<SegmentTemplate {common} startNumber="1" duration="{}" initialization="init.mp4" media="$Number$.m4s"/>"#,
                    self.segments[0].length()
                ),
            ),
            "time" => (
                "isoff-live",
                format!(
                    r#"<SegmentTemplate {common} initialization="init.mp4" media="t$Time$.m4s"><SegmentTimeline>{times}</SegmentTimeline></SegmentTemplate>"#
                ),
            ),
            _ => {
                let urls: String =
                    (1..=TONES).map(|i| format!(r#"<SegmentURL media="{i}.m4s"/>"#)).collect();
                (
                    "isoff-main",
                    format!(
                        r#"<SegmentList {common} duration="{}"><Initialization sourceURL="init.mp4"/>{urls}</SegmentList>"#,
                        self.segments[0].length()
                    ),
                )
            }
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" profiles="urn:mpeg:dash:profile:{profile}:2011" type="static" minBufferTime="PT1.5S" mediaPresentationDuration="PT{:.3}S"><Period start="PT0S"><AdaptationSet id="0" contentType="audio" mimeType="audio/mp4" segmentAlignment="true" startWithSAP="1"><Representation id="140" codecs="mp4a.40.2" audioSamplingRate="{RATE}" bandwidth="64000">{list}</Representation></AdaptationSet></Period></MPD>"#,
            total as f64 / RATE as f64
        )
    }

    fn playlist(&self) -> String {
        let mut out = String::from(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n",
        );
        for (i, s) in self.segments.iter().enumerate() {
            let seconds = s.length() as f64 / RATE as f64;
            out.push_str(&format!("#EXTINF:{seconds:.5},\n{}.aac\n", i + 1));
        }
        out + "#EXT-X-ENDLIST\n"
    }

    fn body(&self, shape: &Shape, file: &str) -> Option<(&'static str, Vec<u8>)> {
        let base = self.segments[0].start;
        let earlier = if shape.from_zero { base } else { 0 };
        let (stem, ending) = file.rsplit_once('.')?;
        Some(match (stem, ending) {
            ("live", "mpd") => ("application/dash+xml", self.manifest(shape).into_bytes()),
            ("live", "m3u8") => ("application/vnd.apple.mpegurl", self.playlist().into_bytes()),
            ("live", "aac") => {
                ("audio/aac", self.segments.iter().flat_map(Segment::adts).collect())
            }
            ("init", _) => {
                let first = &self.segments[0];
                ("audio/mp4", first.whole[..first.header].to_vec())
            }
            (_, "aac") => ("audio/aac", self.numbered(stem)?.adts()),
            _ => {
                let segment = match stem.strip_prefix('t') {
                    Some(time) => {
                        let start = time.parse::<u64>().ok()? + earlier;
                        self.segments.iter().find(|s| s.start == start)?
                    }
                    None => self.numbered(stem)?,
                };
                let body =
                    if shape.whole { segment.whole.clone() } else { segment.bare(earlier) };
                ("audio/mp4", body)
            }
        })
    }

    fn numbered(&self, stem: &str) -> Option<&Segment> {
        self.segments.get(stem.parse::<usize>().ok()?.checked_sub(1)?)
    }
}

async fn answer(
    State(served): State<Arc<Served>>,
    Path((name, file)): Path<(String, String)>,
) -> impl IntoResponse {
    let body = SHAPES.iter().find(|s| s.name == name).and_then(|s| served.body(s, &file));
    match body {
        Some((kind, body)) => {
            served.asked.lock().entry(name).or_default().push(file);
            (StatusCode::OK, [(header::CONTENT_TYPE, kind)], body)
        }
        None => {
            served.asked.lock().entry(name).or_default().push(format!("{file} (404)"));
            (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/plain")], Vec::new())
        }
    }
}

/// Opens a manifest; the error says why not.
fn open_manifest(url: &str) -> windows::core::Result<Result<AdaptiveMediaSource, String>> {
    let opening = AdaptiveMediaSource::CreateFromUriAsync(&Uri::CreateUri(&HSTRING::from(url))?)?;
    let started = Instant::now();
    while opening.Status()?.0 == 0 {
        if started.elapsed() > PATIENCE {
            return Ok(Err("not open in time".into()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let opened = opening.GetResults()?;
    let status = opened.Status()?;
    if status != AdaptiveMediaSourceCreationStatus::Success {
        let code = opened.ExtendedError().map(|e| e.0).unwrap_or_default();
        return Ok(Err(format!("open status {} (0x{code:08X})", status.0)));
    }
    Ok(Ok(opened.MediaSource()?))
}

/// The frames given to Windows by hand, without a manifest.
fn frame_source(segments: &[Segment], adts: bool) -> windows::core::Result<MediaStreamSource> {
    let properties = if adts {
        AudioEncodingProperties::CreateAacAdts(RATE, 1, 64_000)?
    } else {
        AudioEncodingProperties::CreateAac(RATE, 1, 64_000)?
    };
    let source =
        MediaStreamSource::CreateFromDescriptor(&AudioStreamDescriptor::Create(&properties)?)?;
    let frames: VecDeque<Vec<u8>> = segments.iter().flat_map(|s| s.frames.clone()).collect();
    let state = Mutex::new((0u64, frames));
    source.SampleRequested(&TypedEventHandler::new(
        move |_, args: windows::core::Ref<MediaStreamSourceSampleRequestedEventArgs>| {
            let mut state = state.lock();
            // No sample set means the end of the stream.
            let Some(frame) = state.1.pop_front() else { return Ok(()) };
            let ticks = |n: u64| TimeSpan {
                Duration: (n * SAMPLES_PER_FRAME * 10_000_000 / RATE as u64) as i64,
            };
            let writer = DataWriter::new()?;
            writer.WriteBytes(&if adts { adts_frame(&frame) } else { frame })?;
            let sample = MediaStreamSample::CreateFromBuffer(&writer.DetachBuffer()?, ticks(state.0))?;
            sample.SetDuration(ticks(1))?;
            state.0 += 1;
            args.ok()?.Request()?.SetSample(&sample)
        },
    ))?;
    Ok(source)
}

fn play(source: &MediaSource) -> windows::core::Result<String> {
    let player = MediaPlayer::new()?;
    player.CommandManager()?.SetIsEnabled(false)?;
    let (tell, told) = channel();
    let ended = tell.clone();
    player.MediaEnded(&TypedEventHandler::new(move |_, _| {
        let _ = ended.send("ended".to_string());
        Ok(())
    }))?;
    player.MediaFailed(&TypedEventHandler::new(
        move |_, args: windows::core::Ref<MediaPlayerFailedEventArgs>| {
            let args = args.ok()?;
            let _ = tell.send(format!(
                "failed, kind {}, 0x{:08X} {}",
                args.Error()?.0,
                args.ExtendedErrorCode()?.0,
                args.ErrorMessage()?.to_string().trim()
            ));
            Ok(())
        },
    ))?;
    player.SetSource(source)?;
    player.Play()?;
    let result = told.recv_timeout(PATIENCE).unwrap_or("no end in time".into());
    let position = player.PlaybackSession()?.Position()?.Duration as f64 / 10_000_000.0;
    player.Close()?;
    Ok(format!("{result}, position {position:.2}"))
}

/// Decodes to WAV and says how long the sound is and how loud.
fn decode(source: &IMediaSource) -> windows::core::Result<String> {
    let out = InMemoryRandomAccessStream::new()?;
    let profile = MediaEncodingProfile::CreateWav(AudioEncodingQuality::Medium)?;
    let audio = profile.Audio()?;
    let bytes_per_second =
        audio.SampleRate()? as f64 * audio.ChannelCount()? as f64 * audio.BitsPerSample()? as f64 / 8.0;
    let prepared = finish!(
        MediaTranscoder::new()?.PrepareMediaStreamSourceTranscodeAsync(source, &out, &profile)?
    );
    if !prepared.CanTranscode()? {
        return Ok(format!("cannot decode, reason {}", prepared.FailureReason()?.0));
    }
    finish!(prepared.TranscodeAsync()?);
    let size = out.Size()? as u32;
    let reader = DataReader::CreateDataReader(&out.GetInputStreamAt(0)?)?;
    finish!(reader.LoadAsync(size)?);
    let mut wav = vec![0u8; size as usize];
    reader.ReadBytes(&mut wav)?;
    let sound = wav.get(44..).unwrap_or_default();
    let loudest = sound
        .chunks_exact(2)
        .map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs())
        .max()
        .unwrap_or_default();
    Ok(format!("{:.2} s of sound, loudest {loudest}", sound.len() as f64 / bytes_per_second))
}

fn text(result: windows::core::Result<String>) -> String {
    result.unwrap_or_else(|e| format!("error {e}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn which_shapes_play() {
    let served = Arc::new(Served {
        segments: (1..=TONES).map(segment).collect(),
        asked: Mutex::new(HashMap::new()),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route("/:shape/:file", get(answer)).with_state(served.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    tokio::task::spawn_blocking(move || {
        let device = MediaDevice::GetDefaultAudioRenderId(AudioDeviceRole::Default);
        println!("SHAPE sound device: {device:?}");
        std::thread::scope(|threads| {
            for shape in &SHAPES {
                let (served, base) = (&served, format!("http://{address}/{}", shape.name));
                threads.spawn(move || try_shape(shape, served, &format!("{base}/{}", shape.file)));
            }
            for (name, adts) in [("frames-raw", false), ("frames-adts", true)] {
                let segments = &served.segments;
                threads.spawn(move || try_frames(name, segments, adts));
            }
        });
    })
    .await
    .unwrap();
}

fn try_shape(shape: &Shape, served: &Served, url: &str) {
    let name = shape.name;
    let asked = || served.asked.lock().remove(name).unwrap_or_default().join(" ");
    if shape.file == "live.aac" {
        let source =
            Uri::CreateUri(&HSTRING::from(url)).and_then(|uri| MediaSource::CreateFromUri(&uri));
        let played = text(source.and_then(|s| play(&s)));
        println!("SHAPE {name} play: {played} | asked: {}", asked());
        return;
    }
    let opened = |then: &dyn Fn(AdaptiveMediaSource) -> windows::core::Result<String>| {
        text(open_manifest(url).and_then(|opened| match opened {
            Ok(source) => then(source),
            Err(why) => Ok(why),
        }))
    };
    let played = opened(&|source| play(&MediaSource::CreateFromAdaptiveMediaSource(&source)?));
    println!("SHAPE {name} play: {played} | asked: {}", asked());
    let decoded = opened(&|source| decode(&source.cast()?));
    println!("SHAPE {name} decode: {decoded} | asked: {}", asked());
}

fn try_frames(name: &str, segments: &[Segment], adts: bool) {
    let played = frame_source(segments, adts)
        .and_then(|source| MediaSource::CreateFromMediaStreamSource(&source))
        .and_then(|source| play(&source));
    println!("SHAPE {name} play: {}", text(played));
    let decoded = frame_source(segments, adts).and_then(|source| decode(&source.cast()?));
    println!("SHAPE {name} decode: {}", text(decoded));
}
