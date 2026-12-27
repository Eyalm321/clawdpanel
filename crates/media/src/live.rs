//! Reads a live window without the help of the player: the manifest that `/dash`
//! serves, then segment by segment the AAC frames in it. Windows needs this, since
//! its own DASH reader refuses YouTube's kind of manifest.
//!
//! Nothing here trusts its input: a manifest or a segment that is cut short or makes
//! no sense gives an error, never a panic.

use std::ops::Range;
use std::time::Duration;

use bytes::Bytes;
use reqwest::Url;
use roxmltree::{Document, Node};

use crate::error::{Error, Result};
use crate::limit::{self, MAX_ANSWER};

/// Samples in one AAC-LC frame.
pub const SAMPLES_PER_FRAME: u64 = 1024;

/// The proxy may resolve the stream anew within a request, which takes a while.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// The only codec looked for: plain AAC. YouTube has HE-AAC beside it, at a lower
/// rate.
const AAC_LC: &str = "mp4a.40.2";

/// The most frames taken from one segment, minutes of sound. A real one has about 200.
const MAX_FRAMES: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u32,
}

/// Loads a live window through the proxy.
pub struct LiveReader {
    client: reqwest::Client,
    segments: std::vec::IntoIter<Url>,
    cutter: Cutter,
    first: Vec<Bytes>,
    pub format: Format,
    pub window: Window,
}

impl LiveReader {
    /// Loads the manifest and the first segment.
    pub async fn open(url: &str) -> Result<LiveReader> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| Error::new(format!("live stream: {e}")))?;
        let url = Url::parse(url).map_err(|e| Error::new(format!("live stream address: {e}")))?;
        let manifest = load(&client, url.clone()).await?;
        let mut window = read_manifest(&String::from_utf8_lossy(&manifest), &url)?;
        let mut segments = std::mem::take(&mut window.segments).into_iter();
        let first = segments.next().ok_or_else(|| Error::new("live manifest: no segments"))?;
        let mut cutter = Cutter::default();
        let first = cutter.frames(&load(&client, first).await?)?;
        let format = cutter.format().ok_or_else(|| Error::new("live segment: no format"))?;
        Ok(LiveReader { client, segments, cutter, first, format, window })
    }

    /// The frames of the next segment, or `None` at the end of the window.
    pub async fn next(&mut self) -> Result<Option<Vec<Bytes>>> {
        let mut frames = std::mem::take(&mut self.first);
        while frames.is_empty() {
            let Some(url) = self.segments.next() else { return Ok(None) };
            frames = self.cutter.frames(&load(&self.client, url).await?)?;
        }
        Ok(Some(frames))
    }
}

async fn load(client: &reqwest::Client, url: Url) -> Result<Bytes> {
    let failed = |e: reqwest::Error| Error::new(format!("live stream: {}", e.without_url()));
    let answer = client.get(url).send().await.map_err(failed)?;
    let answer = answer.error_for_status().map_err(failed)?;
    limit::body(answer, MAX_ANSWER).await.map_err(|e| Error::new(format!("live stream: {e}")))
}

/// What a manifest says about its best AAC track.
#[derive(Debug)]
pub struct Window {
    pub segments: Vec<Url>,
    pub seconds: f64,
    pub bandwidth: u32,
}

/// Reads a manifest that [`crate::staticize`] rewrote; `at` is where it came from.
pub fn read_manifest(xml: &str, at: &Url) -> Result<Window> {
    let wrong = |what: &str| Error::new(format!("live manifest: {what}"));
    let document = Document::parse(xml).map_err(|e| wrong(&e.to_string()))?;
    // Only the rewrite sets the length: without it the window would start hours ago.
    let seconds = document
        .root_element()
        .attribute("mediaPresentationDuration")
        .and_then(|d| d.strip_prefix("PT")?.strip_suffix('S')?.parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .ok_or_else(|| wrong("no length"))?;
    let bandwidth =
        |node: &Node| node.attribute("bandwidth").and_then(|b| b.parse::<u32>().ok()).unwrap_or(0);
    let track = document
        .descendants()
        .filter(|n| n.has_tag_name_local("Representation"))
        .filter(|n| n.attribute("codecs") == Some(AAC_LC))
        .max_by_key(bandwidth)
        .ok_or_else(|| wrong("no AAC track"))?;

    // Every level may have an address of its own, relative to the one above.
    let mut base = at.clone();
    let mut levels: Vec<Node> = track.ancestors().collect();
    levels.reverse();
    for level in levels {
        let address = level.children().find(|n| n.has_tag_name_local("BaseURL"));
        if let Some(address) = address.and_then(|n| n.text()) {
            base = base.join(address.trim()).map_err(|e| wrong(&format!("address: {e}")))?;
        }
    }
    let segments = track
        .descendants()
        .filter(|n| n.has_tag_name_local("SegmentURL"))
        .map(|n| {
            let media = n.attribute("media").ok_or_else(|| wrong("a segment has no address"))?;
            let url = base.join(media).map_err(|e| wrong(&format!("segment address: {e}")))?;
            // Our own proxy speaks plain http. No other service on this PC is asked.
            if url.scheme() == "https" || url.origin() == at.origin() {
                Ok(url)
            } else {
                Err(wrong("a segment is neither at our proxy nor behind https"))
            }
        })
        .collect::<Result<Vec<Url>>>()?;
    if segments.is_empty() {
        return Err(wrong("no segments"));
    }
    Ok(Window { segments, seconds, bandwidth: bandwidth(&track) })
}

/// The name of an element without its namespace, which YouTube spells its own way.
trait LocalName {
    fn has_tag_name_local(&self, name: &str) -> bool;
}

impl LocalName for Node<'_, '_> {
    fn has_tag_name_local(&self, name: &str) -> bool {
        self.is_element() && self.tag_name().name() == name
    }
}

/// Cuts fragmented MP4 segments into AAC frames.
#[derive(Default)]
pub struct Cutter {
    /// From the newest header. YouTube puts one in every segment, but a segment
    /// without one is fine after the first.
    track: Option<Track>,
}

#[derive(Clone, Copy)]
struct Track {
    id: u64,
    format: Format,
    /// The size of a frame where the segment does not say it.
    frame_size: u64,
}

impl Cutter {
    pub fn format(&self) -> Option<Format> {
        self.track.map(|t| t.format)
    }

    pub fn frames(&mut self, segment: &Bytes) -> Result<Vec<Bytes>> {
        let mut frames = Vec::new();
        // Tables that name the same bytes again and again would fill the memory.
        let mut left = segment.len();
        for part in boxes(segment, 0..segment.len())? {
            match &part.kind {
                b"moov" => {
                    let track = read_header(segment, part.body)?;
                    if self.format().is_some_and(|format| format != track.format) {
                        return Err(Error::new("live segment: the sound format changed"));
                    }
                    self.track = Some(track);
                }
                b"moof" => {
                    let track =
                        self.track.ok_or_else(|| Error::new("live segment: no header"))?;
                    for traf in boxes(segment, part.body)?.into_iter().filter(|b| &b.kind == b"traf")
                    {
                        cut(segment, part.start, traf.body, &track, &mut left, &mut frames)?;
                    }
                }
                _ => {}
            }
        }
        Ok(frames)
    }
}

struct Mp4Box {
    kind: [u8; 4],
    start: usize,
    body: Range<usize>,
}

fn cut_short() -> Error {
    Error::new("live segment: cut short")
}

/// The big-endian number in the `N` bytes at `at`.
fn number<const N: usize>(data: &[u8], at: usize) -> Result<u64> {
    let bytes = at.checked_add(N).and_then(|end| data.get(at..end)).ok_or_else(cut_short)?;
    Ok(bytes.iter().fold(0, |n, b| n << 8 | u64::from(*b)))
}

/// The boxes that lie one after another in `within`.
fn boxes(data: &[u8], within: Range<usize>) -> Result<Vec<Mp4Box>> {
    let mut found = Vec::new();
    let mut at = within.start;
    while at < within.end {
        let kind = (number::<4>(data, at + 4)? as u32).to_be_bytes();
        let (header, size) = match number::<4>(data, at)? {
            // To the end, and a size too large for 4 bytes.
            0 => (8, (within.end - at) as u64),
            1 => (16, number::<8>(data, at + 8)?),
            size => (8, size),
        };
        let end = usize::try_from(size)
            .ok()
            .and_then(|size| at.checked_add(size))
            .filter(|end| *end >= at + header && *end <= within.end)
            .ok_or_else(cut_short)?;
        found.push(Mp4Box { kind, start: at, body: at + header..end });
        at = end;
    }
    Ok(found)
}

/// The first box of a kind in `within`.
fn find(data: &[u8], within: Range<usize>, kind: &[u8; 4]) -> Result<Range<usize>> {
    boxes(data, within)?
        .into_iter()
        .find(|b| &b.kind == kind)
        .map(|b| b.body)
        .ok_or_else(|| {
            Error::new(format!("live segment: no {} box", String::from_utf8_lossy(kind)))
        })
}

/// Reads the sound track out of a `moov` box.
fn read_header(data: &[u8], moov: Range<usize>) -> Result<Track> {
    let mut sound = None;
    for trak in boxes(data, moov.clone())?.into_iter().filter(|b| &b.kind == b"trak") {
        let tkhd = find(data, trak.body.clone(), b"tkhd")?.start;
        let id = number::<4>(data, tkhd + if number::<1>(data, tkhd)? == 0 { 12 } else { 20 })?;
        let mut within = trak.body;
        for kind in [b"mdia", b"minf", b"stbl", b"stsd"] {
            within = find(data, within, kind)?;
        }
        // Version and count come before the entries.
        let entries = (within.start + 8).min(within.end)..within.end;
        if let Ok(entry) = find(data, entries, b"mp4a") {
            // 28 bytes of plain numbers come before the boxes of the entry. The
            // channel count among them is not always right, so the decoder's own
            // description is read.
            let inner = (entry.start + 28).min(entry.end)..entry.end;
            sound = Some((id, read_format(data, find(data, inner, b"esds")?)?));
            break;
        }
    }
    let (id, format) = sound.ok_or_else(|| Error::new("live segment: no AAC track"))?;

    let mut frame_size = 0;
    if let Some(mvex) = boxes(data, moov)?.into_iter().find(|b| &b.kind == b"mvex") {
        for trex in boxes(data, mvex.body)?.into_iter().filter(|b| &b.kind == b"trex") {
            if number::<4>(data, trex.body.start + 4)? == id {
                frame_size = number::<4>(data, trex.body.start + 16)?;
            }
        }
    }
    Ok(Track { id, format, frame_size })
}

/// Reads the `AudioSpecificConfig` in an `esds` box.
fn read_format(data: &[u8], esds: Range<usize>) -> Result<Format> {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let stream = descriptor(data, esds.start + 4, 3)?;
    let flags = number::<1>(data, stream + 2)?;
    let mut at = stream + 3;
    if flags & 0x80 != 0 {
        at += 2;
    }
    if flags & 0x40 != 0 {
        at += 1 + number::<1>(data, at)? as usize;
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    let decoder = descriptor(data, at, 4)?;
    let config = number::<2>(data, descriptor(data, decoder + 13, 5)?)?;
    let (kind, rate, channels) = (config >> 11, config >> 7 & 0xF, config >> 3 & 0xF);
    match RATES.get(rate as usize) {
        Some(rate) if kind == 2 && (1..=6).contains(&channels) => {
            Ok(Format { rate: *rate, channels: channels as u32 })
        }
        _ => Err(Error::new(format!("live segment: unknown AAC format {config:04x}"))),
    }
}

/// Where the content of the descriptor at `at` starts, which must have this tag.
fn descriptor(data: &[u8], at: usize, tag: u64) -> Result<usize> {
    if number::<1>(data, at)? != tag {
        return Err(Error::new("live segment: unknown AAC description"));
    }
    // The length takes one to four bytes; all but the last have the top bit set.
    for i in 1..=4 {
        if number::<1>(data, at + i)? & 0x80 == 0 {
            return Ok(at + i + 1);
        }
    }
    Err(cut_short())
}

/// Adds the frames that one `traf` box describes. `left` is how many bytes of sound
/// the segment can still hold.
fn cut(
    segment: &Bytes,
    moof: usize,
    traf: Range<usize>,
    track: &Track,
    left: &mut usize,
    frames: &mut Vec<Bytes>,
) -> Result<()> {
    let parts = boxes(segment, traf)?;
    let tfhd = parts.iter().find(|b| &b.kind == b"tfhd").ok_or_else(cut_short)?.body.start;
    if number::<4>(segment, tfhd + 4)? != track.id {
        return Ok(());
    }
    let flags = number::<4>(segment, tfhd)?;
    let mut field = tfhd + 8;
    let mut base = moof;
    if flags & 0x1 != 0 {
        base = usize::try_from(number::<8>(segment, field)?).map_err(|_| cut_short())?;
        field += 8;
    }
    // The numbers of the sample entry and of the length of a frame.
    field += 4 * (flags & 0x2 != 0) as usize + 4 * (flags & 0x8 != 0) as usize;
    let frame_size =
        if flags & 0x10 != 0 { number::<4>(segment, field)? } else { track.frame_size };

    let mut at = base;
    for trun in parts.iter().filter(|b| &b.kind == b"trun") {
        let trun = trun.body.start;
        let flags = number::<4>(segment, trun)?;
        let count = number::<4>(segment, trun + 4)?;
        let mut field = trun + 8;
        if flags & 0x1 != 0 {
            let offset = number::<4>(segment, field)? as u32 as i32;
            at = base.checked_add_signed(offset as isize).ok_or_else(cut_short)?;
            field += 4;
        }
        field += 4 * (flags & 0x4 != 0) as usize;
        for _ in 0..count {
            field += 4 * (flags & 0x100 != 0) as usize;
            let mut size = frame_size;
            if flags & 0x200 != 0 {
                size = number::<4>(segment, field)?;
                field += 4;
            }
            field += 4 * (flags & 0x400 != 0) as usize + 4 * (flags & 0x800 != 0) as usize;
            // An empty frame would let a wrong count run on without an end.
            let end = at
                .checked_add(size as usize)
                .filter(|end| *end > at && *end <= segment.len())
                .ok_or_else(cut_short)?;
            *left = left
                .checked_sub(end - at)
                .ok_or_else(|| Error::new("live segment: more sound than bytes"))?;
            if frames.len() == MAX_FRAMES {
                return Err(Error::new("live segment: too many frames"));
            }
            frames.push(segment.slice(at..end));
            at = end;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::staticize::staticize_live_mpd_window;

    const MONO: Format = Format { rate: 44_100, channels: 1 };

    fn tone(number: usize) -> Bytes {
        let path = format!("{}/testdata/tone-{number}.mp4", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(path).unwrap().into()
    }

    fn place() -> Url {
        Url::parse("http://127.0.0.1:1234/dash?id=a").unwrap()
    }

    fn manifest(inner: &str) -> String {
        format!(
            r#"<MPD xmlns="urn:mpeg:DASH:schema:MPD:2011" mediaPresentationDuration="PT10.000S"><Period>{inner}</Period></MPD>"#
        )
    }

    #[test]
    fn reads_the_rewritten_manifest_of_youtube() {
        let body = include_str!("../testdata/live-dynamic.mpd");
        let window =
            read_manifest(&staticize_live_mpd_window(body, 20_000).unwrap(), &place()).unwrap();
        assert_eq!(window.seconds, 20.0);
        assert_eq!(window.bandwidth, 144_000);
        assert_eq!(window.segments.len(), 4);
        for segment in &window.segments {
            assert!(segment.path().contains("/itag/140/"), "{segment}");
            assert!(segment.path().contains("/sq/"), "{segment}");
        }
    }

    #[test]
    fn addresses_join_level_by_level() {
        let list = r#"<SegmentList><SegmentURL media="sq/1?a=1&amp;b=2"/></SegmentList>"#;
        let track = |base: &str| {
            manifest(&format!(
                r#"<BaseURL>/live/</BaseURL><AdaptationSet><Representation codecs="mp4a.40.2">{base}{list}</Representation></AdaptationSet>"#
            ))
        };
        let first = |xml: &str| read_manifest(xml, &place()).unwrap().segments[0].to_string();
        assert_eq!(first(&track("")), "http://127.0.0.1:1234/live/sq/1?a=1&b=2");
        assert_eq!(first(&track("<BaseURL> x/ </BaseURL>")), "http://127.0.0.1:1234/live/x/sq/1?a=1&b=2");
        assert_eq!(first(&track("<BaseURL>https://b.example/</BaseURL>")), "https://b.example/sq/1?a=1&b=2");
    }

    #[test]
    fn segments_come_from_our_proxy_or_by_https() {
        let segment = |address: &str| {
            let xml = manifest(&format!(
                r#"<Representation codecs="mp4a.40.2"><SegmentList><SegmentURL media="{address}"/></SegmentList></Representation>"#
            ));
            read_manifest(&xml, &place()).map(|w| w.segments[0].to_string())
        };
        for good in ["https://b.example/1", "http://127.0.0.1:1234/1"] {
            assert_eq!(segment(good).unwrap(), good);
        }
        for bad in ["http://127.0.0.1:1235/1", "http://localhost:1234/1", "http://b.example/1", "file:///etc/hosts"] {
            assert!(segment(bad).unwrap_err().0.contains("neither"), "{bad}");
        }
    }

    #[test]
    fn a_manifest_without_a_usable_track_is_an_error() {
        let list = r#"<SegmentList><SegmentURL media="1"/></SegmentList>"#;
        let good = format!(r#"<Representation codecs="mp4a.40.2">{list}</Representation>"#);
        assert!(read_manifest(&manifest(&good), &place()).is_ok());
        let not_rewritten = manifest(&good).replace("mediaPresentationDuration", "other");
        for (xml, why) in [
            (manifest(&good.replace("40.2", "40.5")), "no AAC track"),
            (manifest(&good.replace(list, "")), "no segments"),
            (manifest(&good.replace("media=", "other=")), "no address"),
            (not_rewritten, "no length"),
            ("not xml".to_string(), "live manifest"),
        ] {
            let error = read_manifest(&xml, &place()).unwrap_err().0;
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn frames_are_all_of_the_sound_data() {
        let mut cutter = Cutter::default();
        let mut count = 0;
        for i in 1..=6 {
            let segment = tone(i);
            let frames = cutter.frames(&segment).unwrap();
            let sound = find(&segment, 0..segment.len(), b"mdat").unwrap();
            assert_eq!(frames.concat(), segment[sound], "tone {i}");
            count += frames.len() as u64;
        }
        assert_eq!(cutter.format(), Some(MONO));
        let seconds = (count * SAMPLES_PER_FRAME) as f64 / f64::from(MONO.rate);
        assert!((5.9..6.2).contains(&seconds), "{seconds} s");
    }

    #[test]
    fn only_the_first_segment_needs_a_header() {
        let segment = tone(2);
        let moof = boxes(&segment, 0..segment.len()).unwrap();
        let moof = moof.iter().find(|b| &b.kind == b"moof").unwrap().start;
        let bare = segment.slice(moof..);
        assert!(Cutter::default().frames(&bare).is_err());
        let mut cutter = Cutter::default();
        cutter.frames(&tone(1)).unwrap();
        assert_eq!(cutter.frames(&bare).unwrap(), Cutter::default().frames(&segment).unwrap());
    }

    #[test]
    fn the_same_bytes_again_and_again_are_an_error() {
        // The segment's own moof box ten times over: each one points at sound data that
        // lies as far behind it as in the real one.
        let segment = tone(6);
        let parts = boxes(&segment, 0..segment.len()).unwrap();
        let moof = parts.iter().find(|b| &b.kind == b"moof").unwrap();
        let mut many = segment[..moof.start].to_vec();
        for _ in 0..10 {
            many.extend_from_slice(&segment[moof.start..moof.body.end]);
        }
        let sound = segment.len() - moof.body.end;
        many.extend_from_slice(&(sound as u32 + 8).to_be_bytes());
        many.extend_from_slice(b"free");
        many.extend_from_slice(&segment[moof.body.end..]);
        let error = Cutter::default().frames(&many.into()).unwrap_err().0;
        assert!(error.contains("more sound than bytes"), "{error}");
    }

    #[test]
    fn a_segment_of_countless_tiny_frames_is_an_error() {
        fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
        }
        let segment = tone(6);
        let parts = boxes(&segment, 0..segment.len()).unwrap();
        let moov = parts.iter().find(|b| &b.kind == b"moov").unwrap();
        let id = read_header(&segment, moov.body.clone()).unwrap().id as u32;
        let frames_of_one_byte = |count: usize| {
            // The frame size stands in the tfhd box, and the frames start at the moof box.
            let tfhd = [0x10, id, 1].map(u32::to_be_bytes).concat();
            let trun = [0, count as u32].map(u32::to_be_bytes).concat();
            let traf = [mp4_box(b"tfhd", &tfhd), mp4_box(b"trun", &trun)].concat();
            let made = [
                segment[moov.start..moov.body.end].to_vec(),
                mp4_box(b"moof", &mp4_box(b"traf", &traf)),
                mp4_box(b"mdat", &vec![0; count]),
            ];
            Cutter::default().frames(&made.concat().into())
        };
        assert_eq!(frames_of_one_byte(MAX_FRAMES).unwrap().len(), MAX_FRAMES);
        let error = frames_of_one_byte(MAX_FRAMES + 1).unwrap_err().0;
        assert!(error.contains("too many frames"), "{error}");
    }

    #[test]
    fn a_change_of_the_format_is_an_error() {
        let mut cutter = Cutter::default();
        cutter.frames(&tone(1)).unwrap();
        cutter.track.as_mut().unwrap().format.channels = 2;
        assert!(cutter.frames(&tone(2)).unwrap_err().0.contains("format changed"));
    }

    #[test]
    fn broken_segments_never_panic() {
        // The last file has the longest frame table.
        let whole = tone(6);
        let sound = find(&whole, 0..whole.len(), b"mdat").unwrap().start;
        for end in 0..whole.len() {
            let _ = Cutter::default().frames(&whole.slice(..end));
        }
        for at in 0..sound {
            for value in [0x00, 0x01, 0x7F, 0x80, 0xFF] {
                let mut broken = whole.to_vec();
                broken[at] = value;
                let _ = Cutter::default().frames(&broken.into());
            }
        }
    }

    /// An AAC frame with the header that lets a file of them be played.
    fn adts(frame: &[u8], format: Format) -> Vec<u8> {
        let rate = match format.rate {
            48_000 => 3,
            44_100 => 4,
            other => panic!("rate {other}"),
        };
        let (size, channels) = (frame.len() + 7, format.channels as u8);
        let mut out = vec![
            0xFF,
            0xF1,
            (1 << 6) | (rate << 2) | (channels >> 2),
            (channels << 6) | (size >> 11) as u8,
            (size >> 3) as u8,
            ((size & 7) << 5) as u8 | 0x1F,
            0xFC,
        ];
        out.extend_from_slice(frame);
        out
    }

    /// Reads a real live stream into a file that any player can open:
    /// `cargo test -p clawdpanel-media reads_a_real_stream -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "network: live YouTube stream"]
    async fn reads_a_real_stream() {
        use crate::resolver::StreamResolver;
        let resolver = crate::ytdl::YtdlResolver::new(tokio::runtime::Handle::current()).unwrap();
        let track = resolver.resolve("4xDzrJKXOOY", true).await.unwrap();
        let mut reader = LiveReader::open(&track.url).await.unwrap();
        println!("LIVE {:?}, {} s, {} bit/s", reader.format, reader.window.seconds, reader.window.bandwidth);
        let (mut file, mut count) = (Vec::new(), 0);
        for _ in 0..6 {
            let frames = reader.next().await.unwrap().unwrap();
            count += frames.len() as u64;
            file.extend(frames.iter().flat_map(|f| adts(f, reader.format)));
        }
        let path = std::env::temp_dir().join("clawdpanel-live.aac");
        std::fs::write(&path, file).unwrap();
        let seconds = (count * SAMPLES_PER_FRAME) as f64 / f64::from(reader.format.rate);
        println!("LIVE {seconds:.2} s in {}", path.display());
        assert!(seconds > 6.0);
    }
}
