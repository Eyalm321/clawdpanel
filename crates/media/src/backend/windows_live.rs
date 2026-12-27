//! The live radio on Windows. Its own DASH reader refuses YouTube's kind of
//! manifest, so a thread reads the stream ([`crate::live`]) and hands Windows one
//! AAC frame at a time.

use std::collections::VecDeque;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::Instant;

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio_util::sync::{CancellationToken, DropGuard};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::Core::{
    AudioStreamDescriptor, MediaStreamSample, MediaStreamSource, MediaStreamSourceErrorStatus,
    MediaStreamSourceSampleRequest, MediaStreamSourceSampleRequestDeferral,
    MediaStreamSourceSampleRequestedEventArgs,
};
use windows::Media::MediaProperties::AudioEncodingProperties;
use windows::Storage::Streams::DataWriter;

use super::windows::{OPEN_POLL, OPEN_TIMEOUT, TICKS_PER_SECOND};
use crate::error::{Error, Result};
use crate::live::{Format, LiveReader, SAMPLES_PER_FRAME};

/// A live window that Windows can play. Dropping it ends the thread behind it.
pub struct LiveSource {
    pub source: MediaStreamSource,
    handler: i64,
    _stop: DropGuard,
}

impl Drop for LiveSource {
    fn drop(&mut self) {
        let _ = self.source.RemoveSampleRequested(self.handler);
    }
}

/// What the player has to know before it can start.
struct Opened {
    format: Format,
    seconds: f64,
    bandwidth: u32,
}

/// Windows waits for one frame. It gets its answer when this is dropped, so it never
/// waits for a thread that is gone; an answer without a frame means the end.
struct Wanted {
    source: MediaStreamSource,
    request: MediaStreamSourceSampleRequest,
    deferral: MediaStreamSourceSampleRequestDeferral,
}

impl Drop for Wanted {
    fn drop(&mut self) {
        let _ = self.deferral.Complete();
    }
}

/// Opens the live window at `url`, or gives `None` once `replaced` says so.
pub fn open(url: &str, replaced: impl Fn() -> bool) -> Result<Option<LiveSource>> {
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let stop = stop.drop_guard();
    let (tell, told) = channel();
    let (wanted, queue) = unbounded_channel::<Wanted>();
    let url = url.to_string();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::new(format!("live stream: {e}")))?;
    std::thread::Builder::new()
        .name("radio-live".into())
        .spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    _ = stopped.cancelled() => {}
                    _ = feed(&url, tell, queue) => {}
                }
            })
        })
        .map_err(|e| Error::new(format!("spawn live thread: {e}")))?;

    let started = Instant::now();
    let opened = loop {
        match told.recv_timeout(OPEN_POLL) {
            Ok(opened) => break opened?,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::new("the live thread ended"));
            }
            Err(RecvTimeoutError::Timeout) if replaced() => return Ok(None),
            Err(RecvTimeoutError::Timeout) if started.elapsed() >= OPEN_TIMEOUT => {
                return Err(Error::new("the stream did not open in time"));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    };

    let Format { rate, channels } = opened.format;
    let properties = AudioEncodingProperties::CreateAac(rate, channels, opened.bandwidth)?;
    let source =
        MediaStreamSource::CreateFromDescriptor(&AudioStreamDescriptor::Create(&properties)?)?;
    source.SetCanSeek(false)?;
    source.SetDuration(TimeSpan { Duration: (opened.seconds * TICKS_PER_SECOND) as i64 })?;
    let handler = source.SampleRequested(&TypedEventHandler::new(
        move |source: windows::core::Ref<MediaStreamSource>,
              args: windows::core::Ref<MediaStreamSourceSampleRequestedEventArgs>| {
            let request = args.ok()?.Request()?;
            let deferral = request.GetDeferral()?;
            // Without a thread to take it, it is dropped here.
            let _ = wanted.send(Wanted { source: source.ok()?.clone(), request, deferral });
            Ok(())
        },
    ))?;
    Ok(Some(LiveSource { source, handler, _stop: stop }))
}

/// Opens the stream, says how that went, then answers Windows until nobody asks.
async fn feed(url: &str, tell: Sender<Result<Opened>>, mut queue: UnboundedReceiver<Wanted>) {
    let mut reader = match LiveReader::open(url).await {
        Ok(reader) => reader,
        Err(e) => {
            let _ = tell.send(Err(e));
            return;
        }
    };
    let _ = tell.send(Ok(Opened {
        format: reader.format,
        seconds: reader.window.seconds,
        bandwidth: reader.window.bandwidth,
    }));

    let mut frames = VecDeque::new();
    let mut given = 0;
    while let Some(wanted) = queue.recv().await {
        if frames.is_empty() {
            match reader.next().await {
                Ok(more) => frames.extend(more.unwrap_or_default()),
                Err(e) => {
                    log::warn!("[audio] {e}");
                    let _ = wanted
                        .source
                        .NotifyError(MediaStreamSourceErrorStatus::ConnectionToServerLost);
                    return;
                }
            }
        }
        let Some(frame) = frames.pop_front() else { continue };
        let sent = sample(&frame, given, reader.format.rate)
            .and_then(|sample| wanted.request.SetSample(&sample));
        if let Err(e) = sent {
            log::warn!("[audio] live frame: {e}");
            let _ = wanted.source.NotifyError(MediaStreamSourceErrorStatus::Other);
            return;
        }
        given += 1;
    }
}

/// The frame with this number since the start, as Windows takes it.
fn sample(frame: &[u8], number: u64, rate: u32) -> windows::core::Result<MediaStreamSample> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(frame)?;
    let (start, end) = (frame_start(number, rate), frame_start(number + 1, rate));
    let sample = MediaStreamSample::CreateFromBuffer(
        &writer.DetachBuffer()?,
        TimeSpan { Duration: start },
    )?;
    sample.SetDuration(TimeSpan { Duration: end - start })?;
    Ok(sample)
}

/// When a frame starts, in ticks. Counted from the start each time, so rounding does
/// not add up.
fn frame_start(number: u64, rate: u32) -> i64 {
    (number * SAMPLES_PER_FRAME * TICKS_PER_SECOND as u64 / u64::from(rate)) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::windows::tests::serve;
    use std::time::Duration;
    use windows::core::Interface;
    use windows::Media::Core::IMediaSource;
    use windows::Media::MediaProperties::{AudioEncodingQuality, MediaEncodingProfile};
    use windows::Media::Transcoding::MediaTranscoder;
    use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};

    /// Waits for a Windows operation, at most 15 s.
    macro_rules! finish {
        ($operation:expr) => {{
            let operation = $operation;
            let started = Instant::now();
            // 0 is `AsyncStatus::Started`; the crate does not export the type.
            while operation.Status()?.0 == 0 {
                assert!(started.elapsed() < Duration::from_secs(15), "no answer in time");
                std::thread::sleep(Duration::from_millis(10));
            }
            operation.GetResults()?
        }};
    }

    /// Decodes to WAV, which needs no sound device, and gives the seconds of sound
    /// and the loudest sample.
    fn decode(source: &IMediaSource) -> windows::core::Result<(f64, u16)> {
        let out = InMemoryRandomAccessStream::new()?;
        let profile = MediaEncodingProfile::CreateWav(AudioEncodingQuality::Medium)?;
        let audio = profile.Audio()?;
        let bytes_per_second =
            f64::from(audio.SampleRate()? * audio.ChannelCount()? * audio.BitsPerSample()? / 8);
        let prepared = finish!(MediaTranscoder::new()?
            .PrepareMediaStreamSourceTranscodeAsync(source, &out, &profile)?);
        assert!(prepared.CanTranscode()?, "reason {}", prepared.FailureReason()?.0);
        finish!(prepared.TranscodeAsync()?);
        let size = out.Size()? as u32;
        let reader = DataReader::CreateDataReader(&out.GetInputStreamAt(0)?)?;
        finish!(reader.LoadAsync(size)?);
        let mut wav = vec![0u8; size as usize];
        reader.ReadBytes(&mut wav)?;
        let sound = &wav[44..];
        let loudest = sound
            .chunks_exact(2)
            .map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs())
            .max()
            .unwrap_or_default();
        Ok((sound.len() as f64 / bytes_per_second, loudest))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_manifest_gives_sound() {
        let url = format!("{}/dash", serve().await);
        let (seconds, loudest) = tokio::task::spawn_blocking(move || {
            let live = open(&url, || false).unwrap().unwrap();
            decode(&live.source.cast().unwrap()).unwrap()
        })
        .await
        .unwrap();
        println!("  {seconds:.2} s of sound, loudest {loudest}");
        assert!((5.8..6.3).contains(&seconds), "{seconds} s");
        assert!(loudest > 10_000, "loudest {loudest}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_segment_that_is_gone_fails_the_stream() {
        let url = format!("{}/dash-with-a-hole", serve().await);
        let failed = tokio::task::spawn_blocking(move || {
            let live = open(&url, || false).unwrap().unwrap();
            decode(&live.source.cast().unwrap())
        })
        .await
        .unwrap();
        println!("  {failed:?}");
        assert!(failed.is_err(), "{failed:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_track_stops_opening() {
        let url = format!("{}/slow", serve().await);
        let opened = tokio::task::spawn_blocking(move || open(&url, || true).map(|o| o.is_some()));
        assert_eq!(opened.await.unwrap(), Ok(false));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_manifest_is_an_error() {
        let url = format!("{}/none", serve().await);
        let opened = tokio::task::spawn_blocking(move || open(&url, || false).map(|o| o.is_some()));
        let error = opened.await.unwrap().unwrap_err();
        println!("  {error}");
        assert!(error.0.contains("404"), "{error}");
    }

    #[test]
    fn frame_times_do_not_drift() {
        assert_eq!(frame_start(0, 44_100), 0);
        assert_eq!(frame_start(1, 44_100), 232_199);
        // 44100 frames of 1024 samples are exactly 1024 seconds.
        assert_eq!(frame_start(44_100, 44_100), 1024 * TICKS_PER_SECOND as i64);
    }
}
