//! Live-DASH staticizer — a port of Go's `staticizeLiveMPD*`
//! (`internal/radio/radio.go`), which also fills a list that is too short.
//! This is the "playing but silent" fix: it rewrites YouTube's dynamic live MPD
//! into a static one covering the freshest part of the DVR window, shifting
//! `presentationTimeOffset` + `startNumber` by the dropped lead so the sink
//! doesn't schedule audio hours into the future. Every invariant is preserved
//! verbatim, including the `timescale="1000"` assert and the `r=`-repeat
//! rejection — mis-shifting the PTO reproduces the silence bug.

use once_cell::sync::Lazy;
use regex::{Captures, Regex};

use crate::error::{Error, Result};

/// Bounds how much of the DVR window the static manifest exposes, in
/// segment-timescale units (ms — timescale is 1000 by observation). A fresh
/// ~30min tail starts on valid content and still EOSes into a re-resolved window.
const MAX_STATIC_WINDOW_MS: i64 = 30 * 60 * 1000;

static RE_LIVE_ATTRS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"\s*(yt:)?(minimumUpdatePeriod|timeShiftBufferDepth|availabilityStartTime|mpdRequestTime|mpdResponseTime|earliestMediaSequence)="[^"]*""#).unwrap()
});
static RE_SEG_DUR: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<S\b[^>]*?\bd="(\d+)""#).unwrap());
static RE_SEG_START: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<S\b[^>]*?\bt=""#).unwrap());
static RE_SEG_REPEAT: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<S\b[^>]*?\br=""#).unwrap());
static RE_PERIOD_START: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<Period start="PT[0-9.]+S""#).unwrap());
static RE_VIDEO_SET: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?s)<AdaptationSet[^>]*mimeType="video/[^"]*".*?</AdaptationSet>"#).unwrap());
static RE_SEG_URL: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<SegmentURL [^>]*/>"#).unwrap());
static RE_S_ENTRY: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<S\b[^>]*/>"#).unwrap());
static RE_SEG_LIST_BLOCK: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?s)<SegmentList[^>]*>.*?</SegmentList>"#).unwrap());
static RE_START_NUMBER: Lazy<Regex> = Lazy::new(|| Regex::new(r#"startNumber="\d+""#).unwrap());
static RE_PTO_ATTR: Lazy<Regex> = Lazy::new(|| Regex::new(r#"presentationTimeOffset="\d+""#).unwrap());
static RE_REWIND: Lazy<Regex> = Lazy::new(|| Regex::new(r#"\btimeShiftBufferDepth="PT(\d+)(\.\d+)?S""#).unwrap());
static RE_SEG_MEDIA: Lazy<Regex> = Lazy::new(|| Regex::new(r#"^<SegmentURL media="sq/(\d+)(/[^"]*)?"/>$"#).unwrap());
static RE_INT: Lazy<Regex> = Lazy::new(|| Regex::new(r#"\d+"#).unwrap());

/// Static-manifest window bound, overridable via `CLAWDPANEL_LIVE_WINDOW_MS`
/// (for testing the EOS→advance loop without waiting out the full window). The
/// override is logged once. (Go `liveWindowMs`.)
fn live_window_ms() -> i64 {
    use std::sync::Once;
    static LOG_ONCE: Once = Once::new();
    match parse_window_override(std::env::var("CLAWDPANEL_LIVE_WINDOW_MS").ok().as_deref()) {
        Some(n) => {
            LOG_ONCE.call_once(|| {
                log::info!("[radio] live manifest window overridden to {n}ms (CLAWDPANEL_LIVE_WINDOW_MS)");
            });
            n
        }
        None => MAX_STATIC_WINDOW_MS,
    }
}

/// Parses the `CLAWDPANEL_LIVE_WINDOW_MS` value: a positive integer overrides the
/// default; anything else (absent / unparseable / non-positive) yields `None` (use
/// the default). Split out as a pure fn so the precedence is testable without
/// mutating the process-global environment.
fn parse_window_override(raw: Option<&str>) -> Option<i64> {
    raw?.parse::<i64>().ok().filter(|&n| n > 0)
}

/// Freshest segments held back from the live edge. The player edge-tracks and
/// requests near the newest listed segment; if that segment isn't published on the
/// CDN yet it 403s → re-resolve → jump. Holding the listed edge a bit behind the
/// announced edge keeps requests on already-published segments. ~15 segs ≈ 75s of
/// latency-from-live, irrelevant for radio. Overridable via `CLAWD_LIVE_EDGE_TRIM`.
const LIVE_EDGE_TRIM_SEGS: usize = 15;

fn live_edge_trim() -> usize {
    std::env::var("CLAWD_LIVE_EDGE_TRIM")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(LIVE_EDGE_TRIM_SEGS)
}

/// Rewrites YouTube's dynamic live MPD into a static one covering the freshest
/// part of the DVR window. (Go `staticizeLiveMPD`.)
pub fn staticize_live_mpd(body: &str) -> Result<String> {
    staticize_live_mpd_windowed(body, live_window_ms(), live_edge_trim())
}

/// [`staticize_live_mpd`] with an explicit window bound (the tests exercise the
/// trim with a small window). Keeps the historical 5-segment edge trim so the
/// ported fixtures stay byte-exact. (Go `staticizeLiveMPDWindow`.)
pub fn staticize_live_mpd_window(body: &str, window_ms: i64) -> Result<String> {
    staticize_live_mpd_windowed(body, window_ms, 5)
}

/// Inner staticizer: `drop_trailing` = freshest segments held back from the live
/// edge (see [`LIVE_EDGE_TRIM_SEGS`]).
fn staticize_live_mpd_windowed(body: &str, window_ms: i64, drop_trailing: usize) -> Result<String> {
    if !body.contains(r#"type="dynamic""#) {
        return Err(Error::new("MPD is not dynamic"));
    }
    // Drop the video AdaptationSets first (~90% of the doc); the remaining
    // passes then scan a few KB instead.
    let mut out = RE_VIDEO_SET.replace_all(body, "").into_owned();
    out = out.replacen(r#"type="dynamic""#, r#"type="static""#, 1);
    out = RE_LIVE_ATTRS.replace_all(&out, "").into_owned();
    out = RE_PERIOD_START.replace_all(&out, "<Period").into_owned();

    // The PTO arithmetic below assumes ms-granularity <S d="..."> entries, one
    // per segment. Fail loudly if YouTube switches timescale or to r= compaction
    // — silently mis-shifting the PTO reproduces the scheduled-hours-ahead
    // silence this rewrite exists to prevent.
    if !out.contains(r#"timescale="1000""#) {
        return Err(Error::new("segment timeline is not timescale=1000"));
    }
    if RE_SEG_REPEAT.is_match(&out) {
        return Err(Error::new("segment timeline uses r= repeat compaction"));
    }

    out = list_older_segments(body, out, window_ms, drop_trailing);

    // Hold back the freshest `drop_trailing` segments from the live edge so the
    // player doesn't request a listed-but-not-yet-published segment (→ 403).
    out = RE_SEG_LIST_BLOCK
        .replace_all(&out, |caps: &Captures| {
            let mut block = caps[0].to_string();
            block = trim_trailing(&block, &RE_S_ENTRY, drop_trailing);
            block = trim_trailing(&block, &RE_SEG_URL, drop_trailing);
            block
        })
        .into_owned();

    let s_entries: Vec<&str> = RE_S_ENTRY.find_iter(&out).map(|m| m.as_str()).collect();
    if s_entries.is_empty() {
        return Err(Error::new("MPD has no segment timeline"));
    }
    let seg_ms = RE_SEG_DUR
        .captures(&out)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
        .unwrap_or(0);
    if seg_ms <= 0 {
        return Err(Error::new("MPD has no segment duration"));
    }
    let mut keep = (window_ms / seg_ms) as usize;
    if keep < 1 {
        keep = 1;
    }
    if keep > s_entries.len() {
        keep = s_entries.len();
    }

    let drop_count = s_entries.len() - keep;
    let mut dropped_ms: i64 = 0;
    for (i, s) in s_entries.iter().enumerate() {
        let Some(c) = RE_SEG_DUR.captures(s) else {
            continue;
        };
        let ms = c
            .get(1)
            .unwrap()
            .as_str()
            .parse::<i64>()
            .map_err(|e| Error::new(format!("parse segment duration: {e}")))?;
        if i < drop_count {
            dropped_ms += ms;
        }
    }
    // keptMs is the sum of the kept tail — recomputed here so the float format
    // below matches Go's (sum, not count×nominal).
    let kept_ms: i64 = s_entries
        .iter()
        .skip(drop_count)
        .filter_map(|s| RE_SEG_DUR.captures(s))
        .filter_map(|c| c.get(1).and_then(|m| m.as_str().parse::<i64>().ok()))
        .sum();

    out = RE_SEG_LIST_BLOCK
        .replace_all(&out, |caps: &Captures| {
            let mut block = caps[0].to_string();
            block = trim_leading(&block, &RE_S_ENTRY, keep);
            block = trim_leading(&block, &RE_SEG_URL, keep);
            // Shift the attributed SegmentList tag (the one carrying
            // startNumber/PTO) to the trimmed window's start; bare per-
            // Representation tags have neither attribute and pass unchanged.
            block = replace_int_attr(&block, &RE_START_NUMBER, "startNumber", |v| v + drop_count as i64);
            replace_int_attr(&block, &RE_PTO_ATTR, "presentationTimeOffset", |v| v + dropped_ms)
        })
        .into_owned();

    out = out.replacen(
        "<MPD ",
        &format!(
            r#"<MPD mediaPresentationDuration="PT{:.3}S" "#,
            kept_ms as f64 / 1000.0
        ),
        1,
    );
    Ok(out)
}

/// The oldest segments that a stream still serves are not listed: they would be gone by
/// the time the player asks for them.
const REWIND_MARGIN_SEGS: i64 = 3;

/// The most text that the older segments may add to a manifest, for all its lists
/// together. Real ones add about 0.1 MB.
const MAX_ADDED: usize = 4 * 1024 * 1024;

/// Lists older segments too, until `out` covers the window and the held back edge.
/// Some streams list only their last few seconds, which would play as a few seconds
/// between two reloads, but still serve all of `timeShiftBufferDepth`. That is the bound,
/// not `earliestMediaSequence`: the first answer of a session puts that one seconds back.
/// A list that is long enough or has another shape than expected stays as it is.
fn list_older_segments(body: &str, out: String, window_ms: i64, drop_trailing: usize) -> String {
    let Some(add) = older_segments(body, &out, window_ms, drop_trailing) else {
        return out;
    };
    RE_SEG_LIST_BLOCK
        .replace_all(&out, |caps: &Captures| {
            let mut block = caps[0].to_string();
            if let Some(first) = RE_S_ENTRY.find(&block) {
                // Not a copy of the first one, whose other attributes are its own.
                let older = format!(r#"<S d="{}"/>"#, add.seg_ms).repeat(add.count as usize);
                let at = first.start();
                block.insert_str(at, &older);
            }
            if let Some(first) = RE_SEG_URL.find(&block) {
                let rest = RE_SEG_MEDIA.captures(first.as_str()).and_then(|c| c.get(2)).map_or("", |m| m.as_str());
                let older: String = (add.first - add.count..add.first)
                    .map(|seq| format!(r#"<SegmentURL media="sq/{seq}{rest}"/>"#))
                    .collect();
                let at = first.start();
                block.insert_str(at, &older);
            }
            block = replace_int_attr(&block, &RE_START_NUMBER, "startNumber", |v| v - add.count);
            replace_int_attr(&block, &RE_PTO_ATTR, "presentationTimeOffset", |v| v - add.count * add.seg_ms)
        })
        .into_owned()
}

struct OlderSegments {
    /// The first segment listed so far.
    first: i64,
    count: i64,
    seg_ms: i64,
}

/// How many segments can go in front of the listed ones, `None` if none.
fn older_segments(body: &str, out: &str, window_ms: i64, drop_trailing: usize) -> Option<OlderSegments> {
    let int = |re: &Regex, text: &str| RE_INT.find(re.find(text)?.as_str())?.as_str().parse::<i64>().ok();
    let rewind_ms = RE_REWIND.captures(body)?[1].parse::<i64>().ok()?.checked_mul(1000)?;
    let first = int(&RE_START_NUMBER, out)?;
    let offset = int(&RE_PTO_ATTR, out)?;

    // One duration for all, else the older ones may have another. A tiny one would make
    // the list huge.
    let durations: Vec<&str> = RE_SEG_DUR.captures_iter(out).filter_map(|c| c.get(1)).map(|m| m.as_str()).collect();
    let seg_ms = durations.first()?.parse::<i64>().ok().filter(|&ms| ms >= 500)?;
    if durations.iter().any(|d| *d != durations[0]) {
        return None;
    }
    // A start time counts on what comes before it.
    if RE_SEG_START.is_match(out) {
        return None;
    }
    // What one older segment adds, in all lists.
    let mut added = 0;
    // Every list has to count up from `first`, or its older addresses are a guess.
    for block in RE_SEG_LIST_BLOCK.find_iter(out) {
        added += RE_S_ENTRY.find(block.as_str()).map_or(0, |m| m.len());
        added += RE_SEG_URL.find(block.as_str()).map_or(0, |m| m.len());
        let urls = RE_SEG_URL.find_iter(block.as_str());
        for (url, seq) in urls.zip(first..) {
            let media = RE_SEG_MEDIA.captures(url.as_str())?;
            if media[1].parse::<i64>().ok()? != seq {
                return None;
            }
        }
    }

    let want = (window_ms / seg_ms + drop_trailing as i64).min(rewind_ms / seg_ms - REWIND_MARGIN_SEGS);
    // A stream that began a moment ago has nothing before segment 0.
    let count = (want - durations.len() as i64).min(first).min(offset / seg_ms);
    let fits = usize::try_from(count).ok()?.checked_mul(added)? <= MAX_ADDED;
    (count > 0 && fits).then_some(OlderSegments { first, count, seg_ms })
}

/// Rewrites the integer attribute matched by `re` inside `tag` by applying `f`.
/// Tags without the attribute pass unchanged. (Go `replaceInt64Attr`.)
fn replace_int_attr(tag: &str, re: &Regex, name: &str, f: impl Fn(i64) -> i64) -> String {
    re.replace_all(tag, |caps: &Captures| {
        let attr = &caps[0];
        match RE_INT.find(attr).and_then(|m| m.as_str().parse::<i64>().ok()) {
            Some(v) => format!(r#"{name}="{}""#, f(v)),
            None => attr.to_string(),
        }
    })
    .into_owned()
}

/// Removes the last `drop_count` matches of `re` from `body` (keeping the
/// rest + the text between matches).
fn trim_trailing(body: &str, re: &Regex, drop_count: usize) -> String {
    let locs: Vec<(usize, usize)> = re.find_iter(body).map(|m| (m.start(), m.end())).collect();
    if locs.len() <= drop_count {
        return body.to_string();
    }
    let drop = &locs[locs.len() - drop_count..];
    let mut out = String::with_capacity(body.len());
    let mut prev = 0;
    for &(start, end) in drop {
        out.push_str(&body[prev..start]);
        prev = end;
    }
    out.push_str(&body[prev..]);
    out
}

/// Removes all but the last `keep` matches of `re` from `body` (keeping the
/// freshest tail + the text between matches). (Go `trimLeading`.)
fn trim_leading(body: &str, re: &Regex, keep: usize) -> String {
    let locs: Vec<(usize, usize)> = re.find_iter(body).map(|m| (m.start(), m.end())).collect();
    if locs.len() <= keep {
        return body.to_string();
    }
    let drop = &locs[..locs.len() - keep];
    let mut out = String::with_capacity(body.len());
    let mut prev = 0;
    for &(start, end) in drop {
        out.push_str(&body[prev..start]);
        prev = end;
    }
    out.push_str(&body[prev..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixture facts (from the captured manifest; see Go staticize_test.go).
    const FIXTURE_PTO: i64 = 7518965733;
    const FIXTURE_START: i64 = 1503782;
    const FIXTURE_SEG_MS: i64 = 5000;
    const FIXTURE_SEGS: i64 = 12;
    const FIXTURE_LAST_SEG_URL: &str = r#"media="sq/1506656/"#;

    fn fixture() -> String {
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/live-dynamic.mpd"))
            .expect("read fixture")
    }

    fn well_formed(s: &str) -> bool {
        // Real XML parse — the regex surgery removes whole elements, so a mangled
        // trim would leave an unbalanced tree a bracket-count would miss. Mirrors
        // the Go test's `utf8XMLWellFormed` (encoding/xml) acceptance gate.
        roxmltree::Document::parse(s).is_ok()
    }

    #[test]
    fn staticize_untrimmed_keeps_upstream_offsets() {
        let out = staticize_live_mpd(&fixture()).expect("staticize");
        assert!(well_formed(&out));
        assert!(out.contains(r#"type="static""#) && !out.contains(r#"type="dynamic""#));
        for attr in ["minimumUpdatePeriod", "timeShiftBufferDepth", "availabilityStartTime"] {
            assert!(!out.contains(attr), "dynamic attribute {attr} survived");
        }
        assert!(!out.contains(r#"mimeType="video/"#), "video AdaptationSet survived");

        // 30min window ≫ the fixture's 12×5s, and the default 15-seg edge trim
        // exceeds the 12 available → nothing trimmed at all, offsets unchanged.
        assert!(out.contains(&format!(r#"presentationTimeOffset="{FIXTURE_PTO}""#)));
        assert!(out.contains(&format!(r#"startNumber="{FIXTURE_START}""#)));
        assert!(out.contains(r#"mediaPresentationDuration="PT60.000S""#));
    }

    #[test]
    fn staticize_trim_shifts_pto_and_start() {
        // 20s window over 5s segments: keep the last 4, drop the leading 8.
        let out = staticize_live_mpd_window(&fixture(), 20 * 1000).expect("staticize");
        assert!(well_formed(&out));

        let dropped = FIXTURE_SEGS - 5 - 4;
        let want_pto = FIXTURE_PTO + dropped * FIXTURE_SEG_MS;
        let want_start = FIXTURE_START + dropped;
        assert!(out.contains(&format!(r#"presentationTimeOffset="{want_pto}""#)), "PTO not shifted");
        assert!(out.contains(&format!(r#"startNumber="{want_start}""#)), "startNumber not shifted");
        assert!(out.contains(r#"mediaPresentationDuration="PT20.000S""#));

        // Every per-Representation URL list trimmed to 4 (two audio Reps → 8).
        assert_eq!(RE_SEG_URL.find_iter(&out).count(), 8);
        assert!(out.contains(FIXTURE_LAST_SEG_URL), "freshest segment lost");
        assert_eq!(RE_S_ENTRY.find_iter(&out).count(), 4, "want 4 timeline <S> entries");
    }

    /// A stream that lists 3 segments of 2 s, but can be rewound by `rewind` seconds.
    fn short_list(rewind: i64) -> String {
        let urls = |lmt| -> String {
            (5000..5003).map(|n| format!(r#"<SegmentURL media="sq/{n}/lmt/{lmt}"/>"#)).collect()
        };
        format!(
            r#"<MPD xmlns:yt="y" type="dynamic" timeShiftBufferDepth="PT{rewind}.000S" yt:earliestMediaSequence="4993">
<Period start="PT10000.533S">
<SegmentList presentationTimeOffset="10000533" startNumber="5000" timescale="1000">
<SegmentTimeline><S d="2000"/><S d="2000"/><S d="2000"/></SegmentTimeline>
</SegmentList>
<AdaptationSet mimeType="audio/mp4">
<Representation id="139"><SegmentList>{}</SegmentList></Representation>
<Representation id="140"><SegmentList>{}</SegmentList></Representation>
</AdaptationSet>
</Period>
</MPD>"#,
            urls(7),
            urls(8),
        )
    }

    /// The segment numbers of every address list.
    fn listed(mpd: &str) -> Vec<Vec<i64>> {
        let numbers = |block: &str| {
            RE_SEG_URL.find_iter(block).map(|m| RE_SEG_MEDIA.captures(m.as_str()).unwrap()[1].parse().unwrap()).collect()
        };
        RE_SEG_LIST_BLOCK.find_iter(mpd).map(|m| numbers(m.as_str())).filter(|n: &Vec<i64>| !n.is_empty()).collect()
    }

    #[test]
    fn a_short_list_is_filled_with_older_segments() {
        // 20 s are 10 segments, and the 5 freshest are held back.
        let out = staticize_live_mpd_window(&short_list(7200), 20 * 1000).expect("staticize");
        assert!(well_formed(&out));
        let want: Vec<i64> = (4988..4998).collect();
        assert_eq!(listed(&out), [want.clone(), want]);
        assert_eq!(RE_S_ENTRY.find_iter(&out).count(), 10);
        assert!(out.contains(r#"startNumber="4988""#));
        assert!(out.contains(&format!(r#"presentationTimeOffset="{}""#, 10000533 - 12 * 2000)));
        assert!(out.contains(r#"mediaPresentationDuration="PT20.000S""#));
        // Each list keeps its own ending.
        assert!(out.contains("sq/4988/lmt/7") && out.contains("sq/4988/lmt/8"));
    }

    #[test]
    fn a_short_list_is_filled_no_further_than_the_stream_serves() {
        let out = staticize_live_mpd_window(&short_list(26), 60 * 1000).expect("staticize");
        // 26 s are 13 segments, back to 4990, and the 3 oldest are left out.
        let want: Vec<i64> = (4993..4998).collect();
        assert_eq!(listed(&out), [want.clone(), want]);
        assert!(out.contains(r#"startNumber="4993""#));

        // A stream that began a moment ago: segment 0 is the oldest.
        let young = short_list(7200).replace("sq/500", "sq/").replace(r#"startNumber="5000""#, r#"startNumber="0""#);
        let out = staticize_live_mpd_window(&young, 60 * 1000).expect("staticize");
        assert_eq!(listed(&out)[0], [0, 1, 2]);
    }

    #[test]
    fn older_segments_do_not_take_over_the_attributes_of_the_first() {
        let mpd = short_list(7200).replacen(r#"<S d="2000"/>"#, r#"<S d="2000" yt:cuepoint="x"/>"#, 1);
        let out = staticize_live_mpd_windowed(&mpd, 20 * 1000, 0).expect("staticize");
        assert_eq!(listed(&out)[0], (4993..5003).collect::<Vec<i64>>());
        assert_eq!(out.matches("cuepoint").count(), 1);
    }

    #[test]
    fn a_short_list_of_another_shape_stays_as_it_is() {
        let want: Vec<i64> = (5000..5003).collect();
        let same = |mpd: String| {
            let out = staticize_live_mpd_window(&mpd, 20 * 1000).expect("staticize");
            assert!(out.contains(r#"startNumber="5000""#) && out.contains(r#"presentationTimeOffset="10000533""#), "{out}");
            assert_eq!(RE_S_ENTRY.find_iter(&out).count(), 3);
            out
        };
        // Nothing older, or no word of it.
        assert_eq!(listed(&same(short_list(6)))[0], want);
        assert_eq!(listed(&same(short_list(7200).replace("timeShiftBufferDepth", "yt:other")))[0], want);
        // Mixed durations, a gap in the numbers, addresses without a number.
        same(short_list(7200).replacen(r#"<S d="2000"/>"#, r#"<S d="1900"/>"#, 1));
        same(short_list(7200).replace("sq/5001/lmt/8", "sq/6001/lmt/8"));
        same(short_list(7200).replace("sq/", "part/"));
        // A start time, on the first entry or a later one.
        same(short_list(7200).replacen(r#"<S d="2000"/>"#, r#"<S t="9" d="2000"/>"#, 1));
        same(short_list(7200).replace(r#"<S d="2000"/></"#, r#"<S d="2000" t="9"/></"#));
        // The 12 older segments would add too much: a huge address, or a great many lists.
        same(short_list(7200).replace("/lmt/8", &format!("/lmt/{}", "8".repeat(MAX_ADDED / 12))));
        let list = r#"<SegmentList><SegmentURL media="sq/5000/lmt/8"/></SegmentList>"#;
        let many = list.repeat(MAX_ADDED / 12 / 30);
        same(short_list(7200).replace("</AdaptationSet>", &format!("{many}</AdaptationSet>")));
    }

    #[test]
    fn rejects_non_dynamic() {
        assert!(staticize_live_mpd(r#"<MPD type="static"></MPD>"#).is_err());
    }

    // The staticizer also fails loudly on the two shapes that would silently
    // mis-shift the PTO and reproduce the silence bug (timescale ≠ 1000 / r=
    // repeat-compacted timelines). Mutate the fixture to confirm both reject.
    #[test]
    fn rejects_unexpected_timeline_shape() {
        // timescale ≠ 1000 → the ms PTO arithmetic no longer holds; reject.
        let other_ts = fixture().replace(r#"timescale="1000""#, r#"timescale="90000""#);
        assert!(staticize_live_mpd(&other_ts).is_err(), "non-1000 timescale must reject");

        // r=-compacted timeline → one <S> no longer means one segment; reject.
        let with_repeat = fixture().replacen(r#"<S d="5000"/>"#, r#"<S d="5000" r="5"/>"#, 1);
        assert!(staticize_live_mpd(&with_repeat).is_err(), "r= repeat timeline must reject");
    }

    // Acceptance: CLAWDPANEL_LIVE_WINDOW_MS precedence — a positive value wins,
    // everything else falls back to the 30min cap. Tests the pure parser so it
    // never mutates the process-global env (which would race the trims above).
    #[test]
    fn live_window_env_override() {
        assert_eq!(parse_window_override(Some("20000")), Some(20_000));
        assert_eq!(parse_window_override(None), None); // unset → default
        assert_eq!(parse_window_override(Some("0")), None); // non-positive → default
        assert_eq!(parse_window_override(Some("-5")), None);
        assert_eq!(parse_window_override(Some("nope")), None); // unparseable → default
    }
}
