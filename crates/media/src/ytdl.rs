//! YouTube extraction + the local HTTP proxy — a port of Go's `radio.Resolver`
//! (`internal/radio/radio.go`), backed by `rusty_ytdl` instead of
//! `kkdai/youtube`. YouTube changes break this now and then; it sits behind the
//! [`StreamResolver`](crate::StreamResolver) / [`PlaylistExpander`] traits so the
//! rest of the spine stays green if extraction breaks.
//!
//! * Livestreams with a DASH manifest → the local `/dash` proxy (static-DASH
//!   path), reported NOT live so EOS re-resolves a fresh window.
//! * HLS-only livestreams → the HLS URL, reported live.
//! * VOD → the sound-only stream that yt-dlp finds (see `ytdlp`), routed through
//!   the local `/stream` proxy + byte-cache.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Query, State, Path as AxumPath};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use once_cell::sync::Lazy;
use regex::{Captures, Regex};
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::runtime::Handle;
use tokio::sync::{watch, Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

use rusty_ytdl::search::{Playlist, PlaylistSearchOptions};
use rusty_ytdl::{RequestOptions, Video, VideoInfo, VideoOptions};

use crate::address;
use crate::channel::{self, KnownStream};
use crate::error::{Error, Result};
use crate::event::ResolvedTrack;
use crate::limit::{self, MAX_ANSWER};
use crate::proxy::{download_into, ByteCacheMap, VideoCache};
use crate::resolver::{PlaylistExpander, StreamResolver};
use crate::staticize::staticize_live_mpd;
use crate::ytdlp;

/// YouTube signs stream URLs with ~6h expiry; refresh well before. Playlist
/// membership changes far less, so a much longer TTL. (Go constants.)
const CACHE_TTL: Duration = Duration::from_secs(3600);
const PLAYLIST_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
/// dashdemux refetches dynamic manifests every ~2s (~1MB each); cache briefly.
const DASH_BODY_TTL: Duration = Duration::from_millis(1500);

/// Caps concurrent upstream segment fetches. Bounds the deep readahead's startup
/// fan-out so it can't open dozens of googlevideo connections at once (→ 403
/// storm). The on-demand player request acquires this blocking (priority);
/// readahead prefetch yields to it and leaves one slot free, so prefetch can never
/// starve the segment the player needs now. Overridable via `CLAWD_SEG_CONCURRENCY`
/// (2 or more).
const UPSTREAM_CONCURRENCY: usize = 8;
/// Readahead depth: how many segments ahead of the player the proxy keeps warm in
/// RAM. ~2s/segment, so 40 ≈ 80s — comfortably more than one adaptivedemux buffer
/// cycle (~50s), the invariant that turns refill bursts into RAM cache hits.
const READAHEAD_DEPTH: i64 = 40;
/// How many segments past the observed served edge (`max_served_sq`) prefetch may
/// probe — enough to discover the edge advancing, without a 403 storm on
/// not-yet-published segments. Overridable via `CLAWD_PREFETCH_PROBE`.
const PREFETCH_PROBE_MARGIN: i64 = 4;
/// Segment-cache TTL. Must exceed the readahead horizon plus one buffer cycle so a
/// deep-prefetched segment survives until the player reaches it.
const SEGMENT_CACHE_TTL_S: u64 = 180;

/// googlevideo answers an unexpected User-Agent with a 403.
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// For a whole answer, unless the request sets its own limit.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// `/stream` hands a track on as fast as the player takes it, so that answer stays open
/// for as long as the track plays. What ends a dead one is `TRACK_STALL`.
const TRACK_TIMEOUT: Duration = Duration::from_secs(12 * 3600);
const TRACK_STALL: Duration = Duration::from_secs(30);

/// googlevideo also ties an address to the IP that asked for it, so the client sends
/// from `ip`.
fn client_from(ip: IpAddr) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .local_address(ip)
        .timeout(ANSWER_TIMEOUT)
}

/// For manifests and segments: a redirect stays on the stream servers.
fn stream_client(ip: IpAddr) -> reqwest::Result<reqwest::Client> {
    client_from(ip).redirect(address::stream_redirects()).build()
}

static UPSTREAM_SEM: Lazy<tokio::sync::Semaphore> = Lazy::new(|| {
    let n = std::env::var("CLAWD_SEG_CONCURRENCY").ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(UPSTREAM_CONCURRENCY);
    tokio::sync::Semaphore::new(n.max(2))
});

static RE_BASE_URL: Lazy<Regex> = Lazy::new(|| Regex::new(r#"(?s)<BaseURL\b([^>]*)>(.*?)</BaseURL>"#).unwrap());
static RE_SQ: Lazy<Regex> = Lazy::new(|| Regex::new(r#"/sq/(\d+)/"#).unwrap());
static RE_ITAG: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?:/itag/|[?&]itag=)(\d+)").unwrap());

#[derive(Clone, Debug)]
enum SegmentStatus {
    Pending,
    Done(Bytes),
    Failed,
}

#[derive(Clone)]
enum SegmentState {
    InFlight(tokio::sync::watch::Receiver<SegmentStatus>),
    Complete(Bytes),
}

struct SegmentEntry {
    state: SegmentState,
    at: Instant,
}


/// How far the read-ahead of one video has come.
struct ReadAhead {
    /// A segment address of the player and its number: the pattern for the others.
    url: String,
    sq: i64,
    next: i64,
    until: i64,
}

struct TrackEntry {
    track: ResolvedTrack,
    at: Instant,
}
struct PlaylistEntry {
    ids: Vec<String>,
    at: Instant,
}
struct ManifestBody {
    body: Bytes,
    at: Instant,
}

/// Resolver + local proxy. Construct with [`YtdlResolver::new`]; lives for the
/// process (the proxy server task holds a strong `Arc`, matching Go's
/// never-freed `radio.Resolver`).
pub struct YtdlResolver {
    rt: Handle,
    /// For YouTube's own pages.
    http: reqwest::Client,
    http_v4: reqwest::Client,
    http_v6: reqwest::Client,
    port: u16,
    /// How every address of the proxy starts, its key included.
    prefix: String,
    cache: Mutex<HashMap<String, TrackEntry>>,
    /// The video the player asked for last.
    wanted: Arc<Mutex<String>>,
    /// Held while yt-dlp runs, so that only one runs at a time.
    ytdlp: tokio::sync::Mutex<()>,
    playlist_cache: Mutex<HashMap<String, PlaylistEntry>>,
    byte_cache: Mutex<ByteCacheMap>,
    live_dash: Mutex<HashMap<String, String>>,
    live_dash_body: Mutex<HashMap<String, ManifestBody>>,
    bound_clients: Mutex<HashMap<std::net::IpAddr, reqwest::Client>>,
    segment_cache: Mutex<HashMap<String, SegmentEntry>>,
    /// The running read-ahead per video.
    read_ahead: Mutex<HashMap<String, ReadAhead>>,
    /// Highest segment `sq` per video the CDN has actually served (HTTP 200/206),
    /// learned from real fetches. Prefetch probes only just past this so it doesn't
    /// storm googlevideo with 403s on not-yet-published future segments.
    max_served_sq: Mutex<HashMap<String, i64>>,
    /// The CURRENT live-session segment BaseURL per video and format (the googlevideo
    /// prefix before `sq/N/...`), refreshed on every manifest fetch/re-resolve. YouTube
    /// rotates the live session (`ei`) every few minutes and 403s the old session's
    /// segment URLs even though they haven't expired. dashdemux2 keeps requesting
    /// segments off its loaded (now-stale) window; we transparently re-point each
    /// fetch at this current BaseURL (keeping the content-addressed `sq/N/lmt/M`
    /// suffix), so a session rotation never reaches the player as a 403/jump.
    current_baseurl: Mutex<HashMap<(String, String), String>>,
    /// Videos with a running background session-refresher (spawn-once guard).
    refresher_running: Mutex<std::collections::HashSet<String>>,
    /// Last time a segment was served per video — lets the refresher self-stop when
    /// playback stops (don't keep re-resolving a stream nobody is listening to).
    last_segment_at: Mutex<HashMap<String, Instant>>,
}

impl YtdlResolver {
    /// Binds the local proxy to `127.0.0.1:0` and starts serving on `rt`. Errors
    /// only if the listener can't bind or a client can't be made; extraction failures surface later.
    pub fn new(rt: Handle) -> Result<Arc<Self>> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| Error::new(format!("radio: proxy bind: {e}")))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| Error::new(format!("radio: proxy nonblocking: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| Error::new(format!("radio: proxy addr: {e}")))?
            .port();

        let v4 = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let http = client_from(v4).build().unwrap_or_default();
        let failed = |e: reqwest::Error| Error::new(format!("radio: http client: {e}"));
        let http_v4 = stream_client(v4).map_err(failed)?;
        let http_v6 = stream_client(IpAddr::V6(Ipv6Addr::UNSPECIFIED)).map_err(failed)?;
        let own_host = format!("127.0.0.1:{port}");
        let key = address::new_key();
        let resolver = Arc::new(YtdlResolver {
            rt: rt.clone(),
            http,
            http_v4,
            http_v6,
            port,
            prefix: format!("http://{own_host}/{key}/"),
            cache: Mutex::new(HashMap::new()),
            wanted: Arc::default(),
            ytdlp: tokio::sync::Mutex::default(),
            playlist_cache: Mutex::new(HashMap::new()),
            byte_cache: Mutex::new(ByteCacheMap::default()),
            live_dash: Mutex::new(HashMap::new()),
            live_dash_body: Mutex::new(HashMap::new()),
            bound_clients: Mutex::new(HashMap::new()),
            segment_cache: Mutex::new(HashMap::new()),
            read_ahead: Mutex::new(HashMap::new()),
            max_served_sq: Mutex::new(HashMap::new()),
            current_baseurl: Mutex::new(HashMap::new()),
            refresher_running: Mutex::new(std::collections::HashSet::new()),
            last_segment_at: Mutex::new(HashMap::new()),
        });

        let routes = Router::new()
            .route("/stream", get(stream_handler))
            .route("/dash", get(dash_handler))
            .route("/hls/master", get(hls_master_handler))
            .route("/hls/sub", get(hls_sub_handler))
            .route("/proxy_segment/*path", get(proxy_segment_handler))
            .with_state(resolver.clone());
        let app = Router::new()
            .nest(&format!("/{key}"), routes)
            .layer(middleware::from_fn_with_state(own_host, address::only_own_host));
        rt.spawn(async move {
            match tokio::net::TcpListener::from_std(listener) {
                Ok(l) => {
                    if let Err(e) = axum::serve(l, app).await {
                        log::warn!("[radio] proxy server exited: {e}");
                    }
                }
                Err(e) => log::warn!("[radio] proxy listener init failed: {e}"),
            }
        });
        Ok(resolver)
    }

    /// The local proxy port (0 if unbound).
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The address of `path` on the local proxy.
    fn own_url(&self, path: &str) -> String {
        format!("{}{path}", self.prefix)
    }

    /// YouTube's answer for a video. Its manifests are addresses of the stream servers;
    /// the addresses of its formats are neither checked nor used.
    async fn video_info(&self, video_id: &str) -> Result<VideoInfo> {
        let options = VideoOptions {
            request_options: RequestOptions {
                client: Some(self.http.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let video = Video::new_with_options(video_id, options)
            .map_err(|e| Error::new(format!("youtube: new video {video_id}: {e}")))?;
        let mut info = video
            .get_info()
            .await
            .map_err(|e| Error::new(format!("youtube: get video info for {video_id}: {e}")))?;
        keep_stream(&mut info.dash_manifest_url);
        keep_stream(&mut info.hls_manifest_url);
        Ok(info)
    }

    /// The track of a video, if it was resolved a short time ago.
    fn cached_track(&self, video_id: &str) -> Option<ResolvedTrack> {
        let cache = self.cache.lock();
        let entry = cache.get(video_id)?;
        (!entry.track.url.is_empty() && entry.at.elapsed() < CACHE_TTL).then(|| entry.track.clone())
    }

    /// Resolves the underlying stream URL (HLS manifest, `/dash` proxy URL, or a
    /// direct googlevideo VOD URL). (Go `resolveDirect`.)
    async fn resolve_direct(&self, video_id: &str, force_refresh: bool) -> Result<ResolvedTrack> {
        let video_id = video_id.trim();
        if video_id.is_empty() {
            return Err(Error::new("radio: empty video id"));
        }
        if !force_refresh {
            if let Some(track) = self.cached_track(video_id) {
                return Ok(track);
            }
        }

        let info = self.video_info(video_id).await?;

        // Livestream: prefer the DASH manifest (separate fMP4 audio track; HLS is
        // muxed MPEG-TS that clicks every segment). The manifest goes through our
        // local proxy, which staticizes the dynamic live MPD; reported NOT live so
        // playback EOSes at the window end and the station re-resolves a fresh one.
        if self.port != 0 {
            if let Some(dash) = info.dash_manifest_url.as_deref() {
                if !dash.is_empty() {
                    self.live_dash.lock().insert(video_id.to_string(), dash.to_string());
                    self.live_dash_body.lock().remove(video_id);
                    let track = ResolvedTrack {
                        url: self.own_url(&format!("dash?id={video_id}")),
                        is_live: false,
                    };
                    self.store_track(video_id, &track);
                    return Ok(track);
                }
            }
        }
        if let Some(hls) = info.hls_manifest_url.as_deref() {
            if !hls.is_empty() {
                let track = ResolvedTrack { url: hls.to_string(), is_live: true };
                self.store_track(video_id, &track);
                return Ok(track);
            }
        }

        self.resolve_ordinary(video_id, force_refresh).await
    }

    /// Resolves a video that is not live. Ends early once the player wants another one.
    async fn resolve_ordinary(&self, video_id: &str, force_refresh: bool) -> Result<ResolvedTrack> {
        let _only_run = self.ytdlp.lock().await;
        // The run before this one may have been for the same video.
        if !force_refresh {
            if let Some(track) = self.cached_track(video_id) {
                return Ok(track);
            }
        }
        let (wanted, id) = (self.wanted.clone(), video_id.to_string());
        let url = ytdlp::audio_url(video_id, move || *wanted.lock() != id).await?;
        let track = ResolvedTrack { url, is_live: false };
        self.store_track(video_id, &track);
        Ok(track)
    }

    /// Another address for an ordinary video: googlevideo refuses one now and then,
    /// even a new one.
    async fn address_after(&self, video_id: &str, refused: &str) -> Result<ResolvedTrack> {
        {
            let mut cache = self.cache.lock();
            // Another request may have brought a new one already.
            if cache.get(video_id).is_some_and(|entry| entry.track.url == refused) {
                cache.remove(video_id);
            }
        }
        self.resolve_ordinary(video_id, false).await
    }

    fn store_track(&self, video_id: &str, track: &ResolvedTrack) {
        self.cache.lock().insert(
            video_id.to_string(),
            TrackEntry { track: track.clone(), at: Instant::now() },
        );
    }

    /// Returns the cache for `video_id`, kicking off its one-time background
    /// download on first request. (Go `getOrStartCache`.)
    fn get_or_start_cache(self: &Arc<Self>, video_id: &str) -> Arc<VideoCache> {
        let mut bc = self.byte_cache.lock();
        if let Some(vc) = bc.get(video_id) {
            return vc;
        }
        let token = CancellationToken::new();
        let vc = VideoCache::new(token.clone());
        bc.insert(video_id, vc.clone());
        drop(bc);

        let me = Arc::clone(self);
        let id = video_id.to_string();
        let vc2 = vc.clone();
        self.rt.spawn(async move {
            match me.resolve_direct(&id, false).await {
                Ok(t) => {
                    let client = me.client_for_url(&t.url).clone();
                    download_into(client, t.url, vc2, token).await
                }
                Err(e) => {
                    log::warn!("[radio] cache resolve {id} failed: {e}");
                    // download_into not started; mark failed via a no-op cache (the
                    // VideoCache stays incomplete → passthrough handles it).
                }
            }
        });
        vc
    }

    /// Proxies + repairs a livestream's DASH manifest. (Go `serveLiveManifest`.)
    async fn serve_live_manifest(self: &Arc<Self>, video_id: &str) -> Response {
        // Briefly-cached rewritten body (dashdemux refetches every ~2s).
        {
            let bodies = self.live_dash_body.lock();
            if let Some(c) = bodies.get(video_id) {
                if c.at.elapsed() < DASH_BODY_TTL {
                    println!("[Proxy] serve_live_manifest: serving cached manifest for {}", video_id);
                    return dash_response(c.body.clone());
                }
            }
        }
        let upstream = self.live_dash.lock().get(video_id).cloned();
        let upstream_url = match upstream {
            Some(url) => url,
            None => {
                println!("[Proxy] serve_live_manifest: cache missed or cleared due to 403, re-resolving...");
                match self.reresolve_dash(video_id).await {
                    Some(fresh) => fresh,
                    None => {
                        println!("[Proxy] serve_live_manifest: re-resolve failed");
                        return error_response(StatusCode::BAD_GATEWAY, "manifest unavailable");
                    }
                }
            }
        };

        println!("[Proxy] serve_live_manifest: fetching fresh manifest from upstream: {}", upstream_url);
        let body = match self.fetch_manifest(&upstream_url).await {
            Some(b) => b,
            None => {
                println!("[Proxy] serve_live_manifest: fetch_manifest failed, re-resolving...");
                // Upstream manifest URLs expire (~6h) — re-resolve once and retry.
                match self.reresolve_dash(video_id).await {
                    Some(fresh) => {
                        println!("[Proxy] serve_live_manifest: re-resolved fresh manifest: {}", fresh);
                        match self.fetch_manifest(&fresh).await {
                            Some(b) => b,
                            None => {
                                println!("[Proxy] serve_live_manifest: fetch_manifest after re-resolve failed");
                                return error_response(StatusCode::BAD_GATEWAY, "manifest unavailable");
                            }
                        }
                    }
                    None => {
                        println!("[Proxy] serve_live_manifest: re-resolve failed");
                        return error_response(StatusCode::BAD_GATEWAY, "manifest unavailable");
                    }
                }
            }
        };

        let text = String::from_utf8_lossy(&body).into_owned();
        let mut fixed = match staticize_live_mpd(&text) {
            Ok(f) => f,
            Err(e) => {
                log::warn!("[radio] live MPD rewrite failed ({e}); serving original");
                text
            }
        };
        fixed = RE_BASE_URL.replace_all(&fixed, |caps: &Captures| {
            let attrs = &caps[1];
            let url = caps[2].trim();
            // Remember this fetch's session BaseURL as the current one, so segment
            // fetches off a now-stale window get re-pointed here (see remap below).
            self.set_current_baseurl(video_id, url);
            let hex_url = to_hex(url.as_bytes());
            format!("<BaseURL{}>{}</BaseURL>", attrs, self.own_url(&format!("proxy_segment/{hex_url}/")))
        }).into_owned();
        let fixed = Bytes::from(fixed.into_bytes());
        self.live_dash_body.lock().insert(
            video_id.to_string(),
            ManifestBody { body: fixed.clone(), at: Instant::now() },
        );
        // Keep the live session fresh underneath the player so segment fetches never
        // hit a rotated-out session (see remap_to_current_session).
        self.maybe_start_session_refresher(video_id);
        dash_response(fixed)
    }

    /// Fetches a manifest body, returning `None` on transport error / non-200.
    async fn fetch_manifest(&self, url: &str) -> Option<Vec<u8>> {
        let client = self.client_for_url(url);
        let is_v6 = url_prefers_ipv6(url);
        println!("[Proxy] fetch_manifest (is_v6={}): {}", is_v6, url);
        let resp = client.get(url).send().await.ok()?;
        println!("[Proxy] fetch_manifest status: {}", resp.status());
        if resp.status() != StatusCode::OK {
            return None;
        }
        limit::body(resp, MAX_ANSWER).await.ok().map(|b| b.to_vec())
    }

    /// Re-resolves a live stream's upstream DASH URL (expiry recovery).
    async fn reresolve_dash(&self, video_id: &str) -> Option<String> {
        let dash = self.video_info(video_id).await.ok()?.dash_manifest_url?;
        self.live_dash.lock().insert(video_id.to_string(), dash.clone());
        Some(dash)
    }
}

#[async_trait]
impl StreamResolver for YtdlResolver {
    /// Returns the player-facing URL: HLS/dash-proxy as-is, VOD routed through
    /// the local `/stream` proxy. (Go `Resolve`.)
    async fn resolve(&self, video_id: &str, force_refresh: bool) -> Result<ResolvedTrack> {
        *self.wanted.lock() = video_id.trim().to_string();
        let track = self.resolve_direct(video_id, force_refresh).await?;
        if self.port == 0 || track.url.starts_with(&self.prefix) {
            return Ok(track);
        }
        if track.is_live {
            return Ok(ResolvedTrack {
                url: self.own_url(&format!("hls/master?id={}", video_id.trim())),
                is_live: true,
            });
        }
        Ok(ResolvedTrack {
            url: self.own_url(&format!("stream?id={}", video_id.trim())),
            is_live: false,
        })
    }
}

#[async_trait]
impl PlaylistExpander for YtdlResolver {
    /// Returns the ordered video ids of a playlist (cached 6h). (Go
    /// `ExpandPlaylist`.)
    async fn expand_playlist(
        &self,
        playlist_id: &str,
        force_refresh: bool,
        cancel: CancellationToken,
    ) -> Result<Vec<String>> {
        let playlist_id = playlist_id.trim();
        if playlist_id.is_empty() {
            return Err(Error::new("radio: empty playlist id"));
        }
        if !force_refresh {
            let cache = self.playlist_cache.lock();
            if let Some(e) = cache.get(playlist_id) {
                if !e.ids.is_empty() && e.at.elapsed() < PLAYLIST_CACHE_TTL {
                    return Ok(e.ids.clone());
                }
            }
        }

        let url = format!("https://www.youtube.com/playlist?list={playlist_id}");
        let opts = PlaylistSearchOptions { fetch_all: true, ..Default::default() };
        let playlist = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::new("radio: playlist expand cancelled")),
            res = Playlist::get(url, Some(&opts)) => {
                res.map_err(|e| Error::new(format!("youtube: get playlist {playlist_id}: {e}")))?
            }
        };
        let ids: Vec<String> = playlist
            .videos
            .iter()
            .filter(|v| !v.id.is_empty())
            .map(|v| v.id.clone())
            .collect();
        if ids.is_empty() {
            return Err(Error::new(format!("youtube: playlist {playlist_id} has no playable videos")));
        }
        self.playlist_cache.lock().insert(
            playlist_id.to_string(),
            PlaylistEntry { ids: ids.clone(), at: Instant::now() },
        );
        Ok(ids)
    }

    /// Looks the default stations up on their channel. Without an answer it gives the
    /// newest id this version knows.
    async fn current_id(&self, video_id: &str) -> String {
        let Some(stream) = channel::known(video_id.trim()) else {
            return video_id.to_string();
        };
        match self.find_on_channel(stream).await {
            Ok(Some(id)) => return id,
            Ok(None) => log::warn!("[radio] {video_id}: not among its channel's live videos"),
            Err(e) => log::warn!("[radio] {video_id}: channel page: {e}"),
        }
        stream.newest_id().to_string()
    }
}

impl YtdlResolver {
    async fn find_on_channel(&self, stream: &KnownStream) -> Result<Option<String>> {
        // In some countries YouTube shows a consent page instead, until this cookie
        // answers it. The value means "accept all"; the bar sends it with this one
        // request and keeps no cookie from the answer.
        let request = self.http.get(stream.page()).header(header::COOKIE, "SOCS=CAI");
        let answer = request.send().await.and_then(|a| a.error_for_status());
        let answer = answer.map_err(|e| Error::new(e.to_string()))?;
        let page = limit::body(answer, MAX_ANSWER).await?;
        Ok(stream.find(&String::from_utf8_lossy(&page)))
    }
}

// ── axum handlers ──

#[derive(Deserialize)]
struct IdParam {
    id: Option<String>,
}

/// `/stream` (VOD): serve from the immutable RAM buffer once cached, else pass
/// through to googlevideo. (Go `ServeHTTP` VOD path.)
async fn stream_handler(
    State(r): State<Arc<YtdlResolver>>,
    headers: HeaderMap,
    Query(q): Query<IdParam>,
) -> Response {
    let Some(id) = q.id.filter(|s| !s.is_empty()) else {
        return error_response(StatusCode::BAD_REQUEST, "missing video id");
    };
    let vc = r.get_or_start_cache(&id);
    if let Some((buf, total, ctype)) = vc.complete_snapshot() {
        return serve_from_buffer(&headers, buf, total, &ctype);
    }
    r.passthrough(&headers, &id, vc).await
}

/// `/dash` (live): repaired static manifest.
async fn dash_handler(State(r): State<Arc<YtdlResolver>>, Query(q): Query<IdParam>) -> Response {
    let Some(id) = q.id.filter(|s| !s.is_empty()) else {
        return error_response(StatusCode::BAD_REQUEST, "missing video id");
    };
    r.serve_live_manifest(&id).await
}

impl YtdlResolver {
    /// Proxies a single range request straight to googlevideo while the in-RAM
    /// copy is still downloading. (Go `passthrough`.)
    async fn passthrough(&self, headers: &HeaderMap, video_id: &str, vc: Arc<VideoCache>) -> Response {
        let mut track = match self.resolve_direct(video_id, false).await {
            Ok(t) => t,
            Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        };
        let mut asked_again = false;
        let upstream = loop {
            let client = self.client_for_url(&track.url);
            let is_v6 = url_prefers_ipv6(&track.url);
            println!("[Passthrough] Fetching VOD {video_id} (is_v6={is_v6})");

            let mut req = client.get(&track.url)
                .timeout(TRACK_TIMEOUT)
                .header(header::REFERER, "https://www.youtube.com/")
                .header(header::ORIGIN, "https://www.youtube.com");
            if let Some(rng) = headers.get(header::RANGE) {
                req = req.header(header::RANGE, rng);
            }
            let answer = match tokio::time::timeout(ANSWER_TIMEOUT, req.send()).await {
                Ok(Ok(u)) => u,
                Ok(Err(e)) => {
                    // The address stays out of the text: it is signed and names the user's own IP.
                    let e = e.without_url();
                    println!("[Passthrough] request error: {e}");
                    return error_response(StatusCode::BAD_GATEWAY, &e.to_string());
                }
                Err(_) => {
                    println!("[Passthrough] request error: no answer");
                    return error_response(StatusCode::BAD_GATEWAY, "no answer");
                }
            };
            if answer.status() != StatusCode::FORBIDDEN || asked_again {
                break answer;
            }
            asked_again = true;
            println!("[Passthrough] address refused, asking for a new one");
            track = match self.address_after(video_id, &track.url).await {
                Ok(t) => t,
                Err(e) => return error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
            };
        };
        let status = upstream.status();
        println!("[Passthrough] status response: {}", status);
        if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
            let body_text = limit::error_text(upstream).await;
            println!("[Passthrough] error body: {}", body_text);
            return error_response(status, &body_text);
        }

        let total = if let Some(cr) = upstream.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
            cr.rsplit('/').next().and_then(|t| t.trim().parse::<i64>().ok())
        } else {
            upstream.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|t| t.trim().parse::<i64>().ok())
        }.unwrap_or(0);

        let range_h = headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let (start, end, _is_range) = crate::proxy::parse_range(range_h, total);

        let mut builder = Response::builder().status(status);
        for h in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CONTENT_RANGE] {
            if let Some(v) = upstream.headers().get(&h) {
                builder = builder.header(h, v);
            }
        }
        builder = builder.header(header::ACCEPT_RANGES, "bytes");

        let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<Bytes, std::io::Error>>(16);
        let mut upstream_stream = upstream.bytes_stream();

        tokio::spawn(async move {
            let mut bytes_written = 0;
            // Only the wait for googlevideo counts, not the one for the player.
            let mut waiting_since = Instant::now();
            loop {
                // Check if the cache has completed
                if let Some((buf, _total, _ctype)) = vc.complete_snapshot() {
                    println!("[Passthrough] Cache completed! Switching to in-memory buffer at offset {}", start + bytes_written);
                    let current_pos = (start + bytes_written) as usize;
                    let end_pos = (end + 1) as usize;
                    if current_pos < buf.len() && current_pos < end_pos {
                        let slice = buf.slice(current_pos..end_pos.min(buf.len()));
                        let _ = tx.send(Ok(slice)).await;
                    }
                    break;
                }

                use futures_util::StreamExt;
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                        // Wake up periodically to check cache completion status
                        if waiting_since.elapsed() >= TRACK_STALL {
                            println!("[Passthrough] Upstream sends nothing any more");
                            let _ = tx.send(Err(std::io::ErrorKind::TimedOut.into())).await;
                            break;
                        }
                    }
                    next = upstream_stream.next() => {
                        match next {
                            Some(Ok(bytes)) => {
                                let len = bytes.len() as i64;
                                if tx.send(Ok(bytes)).await.is_err() {
                                    break;
                                }
                                bytes_written += len;
                                waiting_since = Instant::now();
                            }
                            Some(Err(e)) => {
                                let e = e.without_url();
                                println!("[Passthrough] Upstream read error: {e}");
                                let _ = tx.send(Err(std::io::Error::other(e))).await;
                                break;
                            }
                            None => {
                                break;
                            }
                        }
                    }
                }
            }
        });

        builder
            .body(Body::from_stream(ReceiverStream(rx)))
            .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "body error"))
    }
}

/// Answers a (possibly ranged) request from the fully-buffered immutable copy.
/// (Go `serveFromBuffer`.)
fn serve_from_buffer(headers: &HeaderMap, buf: Bytes, total: i64, ctype: &str) -> Response {
    let range_h = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (mut start, mut end, is_range) = crate::proxy::parse_range(range_h, total);

    let mut builder = Response::builder().header(header::ACCEPT_RANGES, "bytes");
    if !ctype.is_empty() {
        builder = builder.header(header::CONTENT_TYPE, ctype);
    }
    if is_range {
        builder = builder
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
            .header(header::CONTENT_LENGTH, (end - start + 1).to_string())
            .status(StatusCode::PARTIAL_CONTENT);
    } else {
        builder = builder
            .header(header::CONTENT_LENGTH, total.to_string())
            .status(StatusCode::OK);
    }

    if start < 0 {
        start = 0;
    }
    let hi = buf.len() as i64 - 1;
    if end > hi {
        end = hi;
    }
    let body = if start <= end {
        Body::from(buf.slice(start as usize..=end as usize))
    } else {
        Body::empty()
    };
    builder.body(body).unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "body error"))
}

fn dash_response(body: Bytes) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/dash+xml")
        .body(Body::from(body))
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "body error"))
}

fn error_response(status: StatusCode, msg: &str) -> Response {
    Response::builder()
        .status(status)
        .body(Body::from(msg.to_string()))
        .unwrap()
}

#[derive(Deserialize)]
struct HlsSubParam {
    id: Option<String>,
    url: Option<String>,
}

/// Whether the proxy may fetch `url`. The log line tells a new server name of YouTube
/// from other failures; the address stays out of it.
fn takes(url: &str) -> bool {
    let stream = address::is_stream(url);
    if !stream {
        log::warn!("[radio] proxy: refused an address that is not a stream of YouTube");
    }
    stream
}

/// Drops the address of a manifest that the proxy may not fetch.
fn keep_stream(manifest: &mut Option<String>) {
    if !manifest.as_deref().is_some_and(|url| !url.is_empty() && takes(url)) {
        *manifest = None;
    }
}

fn not_a_stream() -> Response {
    error_response(StatusCode::BAD_REQUEST, "not a stream address")
}

async fn hls_master_handler(
    State(r): State<Arc<YtdlResolver>>,
    Query(q): Query<IdParam>,
) -> Response {
    let Some(id) = q.id.filter(|s| !s.is_empty()) else {
        return error_response(StatusCode::BAD_REQUEST, "missing video id");
    };
    let track = match r.resolve_direct(&id, false).await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let client = r.client_for_url(&track.url);
    let resp = match client.get(&track.url)
        .header(header::REFERER, "https://www.youtube.com/")
        .header(header::ORIGIN, "https://www.youtube.com")
        .send().await {
        Ok(res) => res,
        Err(e) => return error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    if resp.status() != StatusCode::OK {
        return error_response(resp.status(), "failed to fetch HLS master manifest");
    }
    let text = match limit::text(resp, MAX_ANSWER).await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let mut new_lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let hex_url = to_hex(trimmed.as_bytes());
            new_lines.push(r.own_url(&format!("hls/sub?id={id}&url={hex_url}")));
        } else {
            new_lines.push(line.to_string());
        }
    }
    let rewritten = new_lines.join("\n");

    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-mpegURL")
        .body(Body::from(rewritten))
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "body error"))
}

async fn hls_sub_handler(
    State(r): State<Arc<YtdlResolver>>,
    Query(q): Query<HlsSubParam>,
) -> Response {
    let Some(_id) = q.id.filter(|s| !s.is_empty()) else {
        return error_response(StatusCode::BAD_REQUEST, "missing video id");
    };
    let Some(url_hex) = q.url.filter(|s| !s.is_empty()) else {
        return error_response(StatusCode::BAD_REQUEST, "missing sub-playlist url");
    };
    let url_bytes = match from_hex(&url_hex) {
        Some(b) => b,
        None => return error_response(StatusCode::BAD_REQUEST, "invalid hex url"),
    };
    let real_url = match String::from_utf8(url_bytes) {
        Ok(u) => u,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid UTF-8 in url"),
    };
    if !takes(&real_url) {
        return not_a_stream();
    }

    let client = r.client_for_url(&real_url);
    let resp = match client.get(&real_url)
        .header(header::REFERER, "https://www.youtube.com/")
        .header(header::ORIGIN, "https://www.youtube.com")
        .send().await {
        Ok(res) => res,
        Err(e) => return error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    if resp.status() != StatusCode::OK {
        return error_response(resp.status(), "failed to fetch HLS sub-playlist");
    }
    let text = match limit::text(resp, MAX_ANSWER).await {
        Ok(t) => t,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let mut new_lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let hex_url = to_hex(trimmed.as_bytes());
            new_lines.push(r.own_url(&format!("proxy_segment/{hex_url}")));
        } else {
            new_lines.push(line.to_string());
        }
    }
    let rewritten = new_lines.join("\n");

    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-mpegURL")
        .body(Body::from(rewritten))
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "body error"))
}

async fn proxy_segment_handler(
    State(r): State<Arc<YtdlResolver>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    AxumPath(path): AxumPath<String>,
) -> Response {
    let (hex_base, relative_suffix) = if let Some(slash_idx) = path.find('/') {
        (&path[..slash_idx], Some(&path[slash_idx..]))
    } else {
        (path.as_str(), None)
    };

    let original_base_bytes = match from_hex(hex_base) {
        Some(b) => b,
        None => return error_response(StatusCode::BAD_REQUEST, "invalid hex URL"),
    };
    let original_base_url = match String::from_utf8(original_base_bytes) {
        Ok(s) => s,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid UTF-8 in URL"),
    };

    let mut final_url = original_base_url;
    if let Some(suffix) = relative_suffix {
        if final_url.ends_with('/') && suffix.starts_with('/') {
            final_url.push_str(&suffix[1..]);
        } else {
            final_url.push_str(suffix);
        }
    }

    if let Some(query) = uri.query() {
        if final_url.contains('?') {
            final_url.push('&');
        } else {
            final_url.push('?');
        }
        final_url.push_str(query);
    }

    if !takes(&final_url) {
        return not_a_stream();
    }
    r.proxy_segment(&headers, &final_url).await
}

impl YtdlResolver {
    fn client_for_url(&self, url: &str) -> reqwest::Client {
        if let Some(ip) = parse_url_ip(url) {
            println!("[Proxy] client_for_url: parsed IP {} from URL", ip);
            if ip.is_ipv6() {
                let mut map = self.bound_clients.lock();
                if let Some(client) = map.get(&ip) {
                    println!("[Proxy] client_for_url: returning cached client for local IPv6 address {}", ip);
                    return client.clone();
                }
                match stream_client(ip) {
                    Ok(client) => {
                        println!("[Proxy] client_for_url: successfully created and cached client bound to local IPv6 address {}", ip);
                        map.insert(ip, client.clone());
                        return client;
                    }
                    Err(e) => {
                        println!("[Proxy] client_for_url: failed to bind client to local IPv6 address {}: {}", ip, e);
                    }
                }
            } else {
                println!("[Proxy] client_for_url: parsed IP is IPv4, not binding to it");
            }
        } else {
            println!("[Proxy] client_for_url: no IP parsed from URL");
        }
        if url_prefers_ipv6(url) {
            println!("[Proxy] client_for_url: URL prefers IPv6, using default http_v6 client");
            self.http_v6.clone()
        } else {
            println!("[Proxy] client_for_url: URL prefers IPv4/other, using default http_v4 client");
            self.http_v4.clone()
        }
    }

    async fn proxy_segment(self: &Arc<Self>, _headers: &HeaderMap, target_url: &str) -> Response {
        self.trigger_prefetch(target_url);

        match self.fetch_or_await_segment(target_url, None).await {
            Ok(body_bytes) => {
                let mut builder = Response::builder().status(StatusCode::OK);
                builder = builder.header(header::CONTENT_TYPE, "audio/mp4");
                builder = builder.header(header::ACCEPT_RANGES, "bytes");
                builder = builder.header(header::CONTENT_LENGTH, body_bytes.len().to_string());
                builder.body(Body::from(body_bytes)).unwrap()
            }
            Err(e) => {
                error_response(StatusCode::INTERNAL_SERVER_ERROR, &e)
            }
        }
    }

    /// Records that the CDN served `url` (HTTP 200/206), advancing the per-video
    /// observed served edge that bounds the prefetch probe.
    /// Re-points a segment URL at the CURRENT live session's BaseURL. dashdemux2
    /// requests `…/sq/N/lmt/M` off its loaded window, whose BaseURL may belong to a
    /// rotated-out session that now 403s; we keep the content-addressed
    /// `sq/N/lmt/M` tail (identical across sessions) and swap in the freshest
    /// BaseURL so the fetch lands on the live session. No-op until we've cached a
    /// current BaseURL or if the URL has no `sq/` path.
    fn remap_to_current_session(&self, url: &str) -> String {
        let Some(idx) = url.find("sq/") else { return url.to_string() };
        let Some(vid) = parse_video_id(url) else { return url.to_string() };
        let Some(base) = self.current_baseurl.lock().get(&(vid, itag(url))).cloned() else {
            return url.to_string();
        };
        format!("{}/{}", base.trim_end_matches('/'), &url[idx..])
    }

    /// Takes a segment base that a manifest names, for its own format, if it is one
    /// of the stream servers.
    fn set_current_baseurl(&self, video_id: &str, base: &str) -> bool {
        let taken = takes(base);
        if taken {
            let stream = (video_id.to_string(), itag(base));
            self.current_baseurl.lock().insert(stream, base.to_string());
        }
        taken
    }

    fn note_served_sq(&self, url: &str) {
        let sq = RE_SQ.captures(url)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<i64>().ok());
        if let (Some(vid), Some(sq)) = (parse_video_id(url), sq) {
            self.last_segment_at.lock().insert(vid.clone(), Instant::now());
            let mut m = self.max_served_sq.lock();
            let e = m.entry(vid).or_insert(sq);
            if sq > *e {
                *e = sq;
            }
        }
    }

    /// Spawns (once per video) a background loop that re-resolves a fresh live
    /// session every `CLAWD_SESSION_REFRESH_S` (default 90s, under YouTube's ~3min
    /// session rotation) and updates `current_baseurl`, so `remap_to_current_session`
    /// always points segment fetches at a live session and the player never sees a
    /// rotation 403. Self-stops when no segment has been served for a while.
    fn maybe_start_session_refresher(self: &Arc<Self>, video_id: &str) {
        if !self.refresher_running.lock().insert(video_id.to_string()) {
            return; // already running
        }
        let me = Arc::clone(self);
        let vid = video_id.to_string();
        self.rt.spawn(async move {
            let interval = Duration::from_secs(
                std::env::var("CLAWD_SESSION_REFRESH_S").ok()
                    .and_then(|s| s.parse().ok()).unwrap_or(90),
            );
            loop {
                tokio::time::sleep(interval).await;
                // Self-stop if playback has stopped (no recent segment activity).
                let idle = me.last_segment_at.lock().get(&vid).map(|t| t.elapsed());
                if idle.map(|d| d > Duration::from_secs(180)).unwrap_or(true) {
                    me.refresher_running.lock().remove(&vid);
                    println!("[radio] session refresh: stopping for {} (idle)", vid);
                    return;
                }
                me.refresh_session(&vid).await;
            }
        });
    }

    /// Re-resolves a fresh live session and updates `current_baseurl` so segment
    /// fetches (via `remap_to_current_session`) land on a live, non-rotated session.
    /// Called both periodically (background refresher) and reactively (on a player
    /// 403, which usually means the session just rotated).
    async fn refresh_session(self: &Arc<Self>, video_id: &str) {
        if let Some(fresh) = self.reresolve_dash(video_id).await {
            self.take_session(video_id, &fresh).await;
        }
    }

    /// Takes the segment bases of the live session that this manifest names.
    async fn take_session(&self, video_id: &str, manifest_url: &str) {
        if let Some(body) = self.fetch_manifest(manifest_url).await {
            let text = String::from_utf8_lossy(&body);
            for caps in RE_BASE_URL.captures_iter(&text) {
                let base = caps[2].trim();
                if self.set_current_baseurl(video_id, base) {
                    println!("[radio] session refresh: BaseURL updated for {} itag {}", video_id, itag(base));
                }
            }
        }
    }

    fn trigger_prefetch(self: &Arc<Self>, url: &str) {
        let Some(caps) = RE_SQ.captures(url) else {
            return;
        };
        let Some(sq_match) = caps.get(1) else {
            return;
        };
        let Ok(sq_num) = sq_match.as_str().parse::<i64>() else {
            return;
        };

        // Probe ceiling: don't prefetch more than a few segments past the observed
        // served edge — those are not published yet, so they only 403-storm
        // googlevideo (which then throttles the IP, 403ing the *real* segments too).
        let probe_margin: i64 = std::env::var("CLAWD_PREFETCH_PROBE").ok()
            .and_then(|s| s.parse().ok()).unwrap_or(PREFETCH_PROBE_MARGIN);
        let vid = parse_video_id(url).unwrap_or_default();
        let probe_ceil = self.max_served_sq.lock().get(&vid).map(|served| served + probe_margin);

        // Maintain a deep readahead window so the proxy keeps the next ~80s of
        // segments warm in RAM. adaptivedemux2 buffers in bursts: it fills its
        // buffer, stops downloading, drains it to 0%, then refills. A shallow +2
        // prefetch leaves the proxy cold during the ~50s drain, so the refill burst
        // hits (often rate-limited) googlevideo and the buffer can't refill before
        // audio runs out — the periodic ~1-min stall. A window deeper than one
        // buffer cycle means the last fill-burst request pre-warms the *next* refill
        // during the idle drain, so refills are served from RAM. Bounded upstream
        // concurrency + live-priority acquisition (see UPSTREAM_SEM) keep the deep
        // window from starving the on-demand request or stampeding googlevideo.
        let depth: i64 = std::env::var("CLAWD_PREFETCH_DEPTH").ok()
            .and_then(|s| s.parse().ok()).unwrap_or(READAHEAD_DEPTH);
        let until = probe_ceil.map_or(sq_num + depth, |ceil| ceil.min(sq_num + depth));
        {
            let new = ReadAhead { url: url.to_string(), sq: sq_num, next: sq_num + 1, until };
            let mut running = self.read_ahead.lock();
            if let Some(ahead) = running.get_mut(&vid) {
                if itag(&ahead.url) == itag(url) {
                    ahead.next = ahead.next.max(new.next);
                    ahead.until = ahead.until.max(until);
                } else {
                    // The player changed the format, so the job goes on with that one.
                    *ahead = new;
                }
                return;
            }
            running.insert(vid.clone(), new);
        }
        self.rt.spawn(Arc::clone(self).run_read_ahead(vid));
    }

    /// Fetches the segments ahead of the player, the nearest one first. One job per
    /// video does this: with a job per segment, chance gave out the slots, and the
    /// player waited for a next segment that stood in line behind forty others.
    async fn run_read_ahead(self: Arc<Self>, vid: String) {
        loop {
            let permit = read_ahead_slot().await;
            let next = {
                let mut running = self.read_ahead.lock();
                let next = match (permit, running.get_mut(&vid)) {
                    (Some(permit), Some(ahead)) => self.next_ahead(ahead).map(|url| (permit, url)),
                    _ => None,
                };
                if next.is_none() {
                    running.remove(&vid);
                }
                next
            };
            let Some((permit, url)) = next else { return };
            let me = Arc::clone(&self);
            self.rt.spawn(async move {
                let _ = me.fetch_or_await_segment(&url, Some(permit)).await;
            });
        }
    }

    /// The next segment that is neither here nor on its way. Never goes back, so a
    /// segment that is not published yet is asked for once, not again and again.
    fn next_ahead(&self, ahead: &mut ReadAhead) -> Option<String> {
        while ahead.next <= ahead.until {
            let url = ahead
                .url
                .replace(&format!("/sq/{}/", ahead.sq), &format!("/sq/{}/", ahead.next));
            ahead.next += 1;
            let key = self.remap_to_current_session(&url);
            if !self.segment_cache.lock().contains_key(&key) {
                return Some(url);
            }
        }
        None
    }

    /// Takes the fetch that `rx` listens to out of the cache. Another one for the same
    /// segment may have taken its place there and stays.
    fn forget_fetch(&self, url: &str, rx: &watch::Receiver<SegmentStatus>) {
        let mut cache = self.segment_cache.lock();
        let same = cache.get(url).is_some_and(|entry| {
            matches!(&entry.state, SegmentState::InFlight(entry_rx) if entry_rx.same_channel(rx))
        });
        if same {
            cache.remove(url);
        }
    }

    /// Those who wait are told last: they fetch the segment anew, and must not find
    /// the failed fetch.
    fn fetch_failed(&self, url: &str, tx: &watch::Sender<SegmentStatus>) {
        self.forget_fetch(url, &tx.subscribe());
        let _ = tx.send(SegmentStatus::Failed);
    }

    /// The read-ahead comes with its upstream slot; the player, without one, gets its
    /// own here.
    async fn fetch_or_await_segment(
        self: &Arc<Self>,
        url: &str,
        slot: Option<SemaphorePermit<'static>>,
    ) -> std::result::Result<Bytes, String> {
        let is_prefetch = slot.is_some();
        // Re-point onto the CURRENT live session first, so the cache key and the
        // upstream fetch both use fresh-session URLs. A rotated-out session (stale
        // `ei`) thus never reaches the player as a 403 — the root of the periodic
        // jump. No-op until a manifest has been served (current BaseURL cached).
        let remapped = self.remap_to_current_session(url);
        let url = remapped.as_str();
        // Clean up expired segments. The TTL must outlive the readahead horizon
        // (depth × ~2s ≈ 80s) plus the time until playback reaches the segment
        // (~one buffer cycle), or deep-prefetched segments get evicted before use.
        {
            let ttl: u64 = std::env::var("CLAWD_SEG_TTL_S").ok()
                .and_then(|s| s.parse().ok()).unwrap_or(SEGMENT_CACHE_TTL_S);
            let mut cache = self.segment_cache.lock();
            cache.retain(|_, entry| entry.at.elapsed() < Duration::from_secs(ttl));
        }

        loop {
            let state_opt = self.segment_cache.lock().get(url).map(|e| e.state.clone());

            match state_opt {
                Some(SegmentState::Complete(bytes)) => {
                    println!("[ProxySegment] Cache hit for complete segment: {}", url);
                    self.note_served_sq(url);
                    return Ok(bytes);
                }
                Some(SegmentState::InFlight(_)) if is_prefetch => {
                    return Err("already on its way".to_string());
                }
                Some(SegmentState::InFlight(mut rx)) => {
                    println!("[ProxySegment] Request in-flight, awaiting completion for the player: {}", url);
                    let mut success_bytes = None;
                    loop {
                        {
                            let status = rx.borrow();
                            match &*status {
                                SegmentStatus::Done(bytes) => {
                                    println!("[ProxySegment] In-flight request completed successfully: {}", url);
                                    success_bytes = Some(bytes.clone());
                                    break;
                                }
                                SegmentStatus::Failed => {
                                    println!("[ProxySegment] In-flight request failed: {}", url);
                                    break;
                                }
                                SegmentStatus::Pending => {}
                            }
                        }
                        if rx.changed().await.is_err() {
                            println!("[ProxySegment] In-flight request watch channel closed: {}", url);
                            break;
                        }
                    }
                    if let Some(bytes) = success_bytes {
                        return Ok(bytes);
                    }
                    println!("[ProxySegment] In-flight request failed. Removing from cache and retrying upstream fetch directly.");
                    self.forget_fetch(url, &rx);
                }
                None => {
                    // Initialize in-flight state
                    let (tx, rx) = tokio::sync::watch::channel(SegmentStatus::Pending);
                    self.segment_cache.lock().insert(
                        url.to_string(),
                        SegmentEntry {
                            state: SegmentState::InFlight(rx),
                            at: Instant::now(),
                        },
                    );

                    println!("[ProxySegment] Cache miss (is_prefetch={}), fetching segment from upstream: {}", is_prefetch, url);
                    let _slot = match slot {
                        Some(slot) => slot,
                        None => UPSTREAM_SEM.acquire().await.unwrap(),
                    };
                    // On-demand (player) 403: the live-edge segment is announced in the
                    // manifest but the CDN hasn't started serving it yet. Returning the
                    // 403 to dashdemux makes souphttpsrc treat it as FATAL → pipeline
                    // restart; the old fix (clear manifest + re-resolve) handed dashdemux
                    // a forward-shifted window = the "jump to live". Instead ABSORB it in
                    // the proxy: retry the SAME url (same host) with backoff until the
                    // segment publishes (~one segment duration), capped under souphttpsrc's
                    // ~15s read timeout, touching nothing. The deep readahead keeps the
                    // buffer warm so the brief wait is usually hidden. Only a 403 that
                    // persists past the budget falls back to the (rare) manifest re-resolve
                    // — still better than a hard pipeline restart. Prefetch never blocks.
                    let edge_retries: u32 = std::env::var("CLAWD_EDGE_403_RETRIES").ok()
                        .and_then(|s| s.parse().ok()).unwrap_or(18);
                    let edge_backoff_ms: u64 = std::env::var("CLAWD_EDGE_403_BACKOFF_MS").ok()
                        .and_then(|s| s.parse().ok()).unwrap_or(700);
                    let mut attempt: u32 = 0;
                    let mut refreshed = false;
                    let body_bytes = loop {
                        // Re-point at the LATEST live session every attempt — a reactive
                        // refresh below (or the background refresher) may have advanced
                        // current_baseurl. remap is idempotent, so this just swaps in the
                        // freshest BaseURL. Recompute the IP-bound client to match.
                        let fetch_url = self.remap_to_current_session(url);
                        let client = self.client_for_url(&fetch_url);
                        let upstream = match client.get(&fetch_url)
                            .header(header::REFERER, "https://www.youtube.com/")
                            .header(header::ORIGIN, "https://www.youtube.com")
                            .send().await
                        {
                            Ok(u) => u,
                            Err(e) => {
                                println!("[ProxySegment] upstream send error: {}", e);
                                self.fetch_failed(url, &tx);
                                return Err(e.to_string());
                            }
                        };

                        let status = upstream.status();
                        println!("[ProxySegment] upstream status response: {}", status);

                        // A player 403 is usually a ROTATED-OUT session (the old `ei` was
                        // killed server-side), not a not-yet-published edge. On the first
                        // one, refresh the live session and retry on the fresh BaseURL
                        // BEFORE spending edge-retries — recovers in ~1 re-resolve instead
                        // of a multi-second retry storm + jump.
                        if status == StatusCode::FORBIDDEN && !is_prefetch {
                            if !refreshed {
                                refreshed = true;
                                if let Some(vid) = parse_video_id(&fetch_url) {
                                    self.refresh_session(&vid).await;
                                }
                                continue;
                            }
                        }

                        // Transient live-edge 403 on a player request → wait for the
                        // segment to publish and retry; do NOT touch the manifest.
                        if status == StatusCode::FORBIDDEN && !is_prefetch && attempt < edge_retries {
                            attempt += 1;
                            println!("[ProxySegment] live-edge 403 (not-yet-served) for {}, retry {}/{} in {}ms (proxy-absorbed, NOT re-resolving)",
                                url, attempt, edge_retries, edge_backoff_ms);
                            tokio::time::sleep(Duration::from_millis(edge_backoff_ms)).await;
                            continue;
                        }

                        if status == StatusCode::FORBIDDEN {
                            if !is_prefetch {
                                // Past the retry budget → persistent; last-resort
                                // re-resolve (rare jump, still beats a fatal restart).
                                if let Some(video_id) = parse_video_id(url) {
                                    println!("[ProxySegment] persistent 403 for video_id: {} after {} retries, re-resolving manifest", video_id, attempt);
                                    self.live_dash.lock().remove(&video_id);
                                    self.live_dash_body.lock().remove(&video_id);
                                }
                            } else {
                                println!("[ProxySegment] Prefetch got 403 Forbidden for: {} (not clearing manifest cache)", url);
                            }
                        }
                        if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
                            let body_text = limit::error_text(upstream).await;
                            println!("[ProxySegment] upstream error body (after {attempt} retries): {}", body_text);
                            self.fetch_failed(url, &tx);
                            return Err(format!("upstream returned error status: {}", status));
                        }

                        match limit::body(upstream, MAX_ANSWER).await {
                            Ok(b) => break b,
                            Err(e) => {
                                println!("[ProxySegment] upstream bytes read error: {}", e);
                                self.fetch_failed(url, &tx);
                                return Err(e.to_string());
                            }
                        }
                    };

                    // Store as completed
                    {
                        let mut cache = self.segment_cache.lock();
                        cache.insert(
                            url.to_string(),
                            SegmentEntry {
                                state: SegmentState::Complete(body_bytes.clone()),
                                at: Instant::now(),
                            },
                        );
                    }

                    // Notify all listeners
                    let _ = tx.send(SegmentStatus::Done(body_bytes.clone()));
                    self.note_served_sq(url);
                    return Ok(body_bytes);
                }
            }
        }
    }
}

/// Waits up to 10 s for an upstream slot, without a place in line: a waiting player
/// goes first, and one slot stays free for it. Without a slot the read-ahead ends,
/// until the player's next request starts it again.
async fn read_ahead_slot() -> Option<SemaphorePermit<'static>> {
    for _ in 0..200 {
        if let Some(slot) = slot_beside_a_free_one(&UPSTREAM_SEM) {
            return Some(slot);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// Takes two slots in one step and gives one back. Looking first and then taking one
/// would let two stations take the last two.
fn slot_beside_a_free_one(slots: &Semaphore) -> Option<SemaphorePermit<'_>> {
    slots.try_acquire_many(2).ok()?.split(1)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn from_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        let b = u8::from_str_radix(&hex[i..i + 2], 16).ok()?;
        bytes.push(b);
    }
    Some(bytes)
}

fn url_prefers_ipv6(url: &str) -> bool {
    let ip_str = if let Some(pos) = url.find("/ip/") {
        &url[pos + 4..]
    } else if let Some(pos) = url.find("ip=") {
        &url[pos + 3..]
    } else {
        return false;
    };
    let end = ip_str.find(['/', '&']).unwrap_or(ip_str.len());
    let ip = &ip_str[..end];
    ip.contains(':') || ip.contains("%3A") || ip.contains("%3a")
}

fn parse_url_ip(url: &str) -> Option<std::net::IpAddr> {
    let ip_str = if let Some(pos) = url.find("/ip/") {
        &url[pos + 4..]
    } else if let Some(pos) = url.find("ip=") {
        &url[pos + 3..]
    } else {
        return None;
    };
    let end = ip_str.find(['/', '&']).unwrap_or(ip_str.len());
    let ip_raw = &ip_str[..end];
    let decoded = ip_raw.replace("%3A", ":").replace("%3a", ":");
    decoded.parse::<std::net::IpAddr>().ok()
}

/// The number YouTube gives the audio format of a segment address; empty without one.
fn itag(url: &str) -> String {
    RE_ITAG.captures(url).map_or_else(String::new, |caps| caps[1].to_string())
}

fn parse_video_id(url: &str) -> Option<String> {
    let id_str = if let Some(pos) = url.find("/id/") {
        &url[pos + 4..]
    } else if let Some(pos) = url.find("id=") {
        &url[pos + 3..]
    } else {
        return None;
    };
    let end = id_str.find(['/', '&']).unwrap_or(id_str.len());
    let raw_id = &id_str[..end];
    let dot_end = raw_id.find('.').unwrap_or(raw_id.len());
    Some(raw_id[..dot_end].to_string())
}

struct ReceiverStream(tokio::sync::mpsc::Receiver<std::result::Result<Bytes, std::io::Error>>);

impl futures_util::Stream for ReceiverStream {
    type Item = std::result::Result<Bytes, std::io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that only counts what reaches it. `/away` leads to `/there`.
    async fn counting_server() -> (String, Arc<Mutex<Vec<String>>>) {
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = asked.clone();
        let app = Router::new().fallback(move |uri: axum::http::Uri| async move {
            log.lock().push(uri.path().to_string());
            let mut answer = Response::builder();
            if uri.path() == "/away" {
                answer = answer.status(StatusCode::FOUND).header(header::LOCATION, "/there");
            }
            answer.body(Body::empty()).unwrap()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (server, asked)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_proxy_answers_only_with_its_key_and_its_own_host() {
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let status = |url: String, host: Option<&'static str>| {
            let mut request = client.get(url);
            if let Some(host) = host {
                request = request.header(header::HOST, host);
            }
            async move { request.send().await.unwrap().status() }
        };
        let origin = format!("http://127.0.0.1:{}", resolver.port());
        let other = YtdlResolver::new(Handle::current()).unwrap();
        let other_key = other.prefix.split('/').nth(3).unwrap().to_string();
        // Without an id or with an address that is no hex a handler answers 400: the
        // request came through.
        for path in ["stream", "dash", "hls/master", "hls/sub", "proxy_segment/x"] {
            assert_eq!(status(resolver.own_url(path), None).await, StatusCode::BAD_REQUEST, "{path}");
            for wrong in [format!("{origin}/{path}"), format!("{origin}/{other_key}/{path}")] {
                assert_eq!(status(wrong, None).await, StatusCode::NOT_FOUND, "{path}");
            }
            for host in ["example.com", "localhost", "127.0.0.1", "127.0.0.1:1"] {
                assert_eq!(status(resolver.own_url(path), Some(host)).await, StatusCode::FORBIDDEN, "{path} {host}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_proxy_fetches_only_from_the_stream_servers() {
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        let (server, asked) = counting_server().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for bad in [
            format!("{server}/a"),
            server.replace("http:", "https:"),
            "http://rr1---sn-abc.googlevideo.com/a".to_string(),
            "https://203.0.113.5/".to_string(),
        ] {
            let hex = to_hex(bad.as_bytes());
            for path in [
                format!("hls/sub?id=a&url={hex}"),
                format!("proxy_segment/{hex}"),
                format!("proxy_segment/{hex}/sq/1/lmt/1"),
            ] {
                let answer = client.get(resolver.own_url(&path)).send().await.unwrap();
                assert_eq!(answer.status(), StatusCode::BAD_REQUEST, "{bad} {path}");
                assert_eq!(answer.text().await.unwrap(), "not a stream address");
            }
        }
        assert!(asked.lock().is_empty(), "{:?}", asked.lock());

        let client = resolver.client_for_url("https://a.googlevideo.com/a");
        assert!(client.get(format!("{server}/away")).send().await.unwrap_err().is_redirect());
        assert_eq!(*asked.lock(), ["/away"]);
    }

    #[test]
    fn only_stream_addresses_of_an_answer_are_kept() {
        let good = "https://manifest.googlevideo.com/api/manifest/dash/id/a.1";
        let kept = |url: &str| {
            let mut manifest = Some(url.to_string());
            keep_stream(&mut manifest);
            manifest
        };
        assert_eq!(kept(good).as_deref(), Some(good));
        for bad in ["", "http://manifest.googlevideo.com/a", "https://example.com/a", "http://127.0.0.1:1/a"] {
            assert_eq!(kept(bad), None, "{bad}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_manifest_leads_segments_only_to_the_stream_servers() {
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        let good = "https://rr1---sn-abc.googlevideo.com/videoplayback/id/a.1/";
        for (video, base, kept) in [
            ("one", good, Some(good.to_string())),
            ("two", "http://127.0.0.1:1/", None),
            ("three", "https://example.com/", None),
        ] {
            let manifest = format!("<MPD><BaseURL>{base}</BaseURL></MPD>");
            let app = Router::new().fallback(move || async move { manifest });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let server = format!("http://{}/", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            resolver.live_dash.lock().insert(video.to_string(), server);
            assert_eq!(resolver.serve_live_manifest(video).await.status(), StatusCode::OK);
            let stream = (video.to_string(), String::new());
            assert_eq!(resolver.current_baseurl.lock().get(&stream).cloned(), kept, "{base}");
        }
    }

    /// A live manifest names a segment base for each audio format. A segment must
    /// stay in its own format when it moves to a newer session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_segment_keeps_its_format_in_a_newer_session() {
        let base = |session: &str, itag: u32| {
            format!("https://rr1---sn-abc.googlevideo.com/videoplayback/ei/{session}/id/live.5/itag/{itag}/")
        };
        let app = Router::new().route(
            "/:session",
            get(move |AxumPath(session): AxumPath<String>| async move {
                let bases = [139, 140].map(|itag| format!("<BaseURL>{}</BaseURL>", base(&session, itag)));
                format!("<MPD>{}</MPD>", bases.concat())
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        let check = |session: &str| {
            for itag in [139, 140] {
                let asked = format!("{}sq/7/lmt/1", base("old", itag));
                let expected = format!("{}sq/7/lmt/1", base(session, itag));
                assert_eq!(resolver.remap_to_current_session(&asked), expected);
            }
        };

        resolver.live_dash.lock().insert("live".to_string(), format!("{server}/first"));
        assert_eq!(resolver.serve_live_manifest("live").await.status(), StatusCode::OK);
        check("first");
        resolver.take_session("live", &format!("{server}/second")).await;
        check("second");
    }

    /// The player asks for the next segment within moments of the first one, so the
    /// segments it needs first have to come first.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_read_ahead_starts_with_the_nearest_segment_and_never_holds_up_the_player() {
        let asked: Arc<Mutex<Vec<(String, i64)>>> = Arc::default();
        let log = asked.clone();
        let app = Router::new().route(
            "/id/:video/sq/:sq/lmt/1",
            get(move |AxumPath((video, sq)): AxumPath<(String, i64)>| async move {
                log.lock().push((video, sq));
                tokio::time::sleep(Duration::from_millis(100)).await;
                "sound"
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        let none = HeaderMap::new();
        let segment = |video: &str, sq: i64| format!("{server}/id/{video}/sq/{sq}/lmt/1");
        let order = |video: &str| -> Vec<i64> {
            asked.lock().iter().filter(|(v, _)| v == video).map(|(_, sq)| *sq).collect()
        };
        let all_asked = |video: &'static str, count: usize| async move {
            for _ in 0..200 {
                if order(video).len() >= count {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            order(video)
        };

        assert_eq!(resolver.proxy_segment(&none, &segment("first", 100)).await.status(), StatusCode::OK);
        let count = READAHEAD_DEPTH as usize + 1;
        let first = all_asked("first", count).await;
        assert_eq!(first.len(), count, "{first:?}");
        for (place, sq) in first.iter().enumerate() {
            // Requests that run side by side may arrive in any order.
            let ahead = sq - 100 - place as i64;
            assert!(ahead <= UPSTREAM_CONCURRENCY as i64, "{sq} too early: {first:?}");
        }

        // A segment the read-ahead has not come to yet goes out at once.
        let (one, far) = (segment("second", 100), segment("second", 130));
        let (a, b) = tokio::join!(resolver.proxy_segment(&none, &one), resolver.proxy_segment(&none, &far));
        assert_eq!((a.status(), b.status()), (StatusCode::OK, StatusCode::OK));
        let second = order("second");
        let place = second.iter().position(|sq| *sq == 130).unwrap();
        assert!(place <= 2 * UPSTREAM_CONCURRENCY, "{second:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_read_ahead_follows_the_player_to_another_format() {
        let asked: Arc<Mutex<Vec<(u32, i64)>>> = Arc::default();
        let log = asked.clone();
        let app = Router::new().route(
            "/id/live/itag/:itag/sq/:sq/lmt/1",
            get(move |AxumPath(segment): AxumPath<(u32, i64)>| async move {
                log.lock().push(segment);
                tokio::time::sleep(Duration::from_millis(50)).await;
                "sound"
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let resolver = YtdlResolver::new(Handle::current()).unwrap();

        resolver.trigger_prefetch(&format!("{server}/id/live/itag/139/sq/100/lmt/1"));
        resolver.trigger_prefetch(&format!("{server}/id/live/itag/140/sq/100/lmt/1"));
        let count = |itag: u32| asked.lock().iter().filter(|(i, _)| *i == itag).count();
        for _ in 0..200 {
            if count(140) >= READAHEAD_DEPTH as usize {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(count(140), READAHEAD_DEPTH as usize);
        // Only what was already on its way still comes in the old format.
        assert!(count(139) < UPSTREAM_CONCURRENCY, "{}", count(139));
    }

    #[test]
    fn the_read_ahead_never_takes_the_last_slot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // With two slots, no more than one may ever be in use.
        let (slots, used, taken) = (Semaphore::new(2), AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..20_000 {
                        if let Some(slot) = slot_beside_a_free_one(&slots) {
                            assert_eq!(used.fetch_add(1, Ordering::SeqCst), 0);
                            taken.fetch_add(1, Ordering::SeqCst);
                            used.fetch_sub(1, Ordering::SeqCst);
                            drop(slot);
                        }
                    }
                });
            }
        });
        assert!(taken.into_inner() > 0);
        assert_eq!(slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn a_failed_fetch_takes_only_itself_out_of_the_cache() {
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        let in_flight = |rx: &watch::Receiver<SegmentStatus>| SegmentEntry {
            state: SegmentState::InFlight(rx.clone()),
            at: Instant::now(),
        };
        let (failed, waiting) = watch::channel(SegmentStatus::Pending);
        let (_newer, newer) = watch::channel(SegmentStatus::Pending);

        resolver.segment_cache.lock().insert("a".into(), in_flight(&waiting));
        resolver.fetch_failed("a", &failed);
        assert!(!resolver.segment_cache.lock().contains_key("a"));
        assert!(matches!(&*waiting.borrow(), SegmentStatus::Failed));

        resolver.segment_cache.lock().insert("a".into(), in_flight(&newer));
        resolver.fetch_failed("a", &failed);
        assert!(resolver.segment_cache.lock().contains_key("a"));
    }

    #[test]
    #[ignore]
    fn test_fetch_segment() {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let _resolver = YtdlResolver::new(tokio::runtime::Handle::current()).unwrap();
            let video = Video::new("4xDzrJKXOOY").unwrap();
            let info = video.get_info().await.unwrap();
            println!("Parsed DASH Manifest URL: {:?}", info.dash_manifest_url);
            println!("Parsed HLS Manifest URL: {:?}", info.hls_manifest_url);
            
            let hls_url = info.hls_manifest_url.clone().expect("HLS manifest URL not found");
            println!("HLS URL: {}", hls_url);
            
            // Fetch the HLS master manifest
            let client = reqwest::Client::new();
            let resp = client.get(&hls_url)
                .header("Referer", "https://www.youtube.com/")
                .header("Origin", "https://www.youtube.com")
                .send()
                .await
                .unwrap();
            let manifest_text = resp.text().await.unwrap();
            
            // Extract the first sub-playlist URL
            let mut sub_url = String::new();
            for line in manifest_text.lines() {
                if line.starts_with("https://") {
                    sub_url = line.to_string();
                    break;
                }
            }
            assert!(!sub_url.is_empty(), "No sub-playlist URL found");
            println!("Sub URL: {}", sub_url);
            
            // Fetch the sub-playlist
            let resp = client.get(&sub_url)
                .header("Referer", "https://www.youtube.com/")
                .header("Origin", "https://www.youtube.com")
                .send()
                .await
                .unwrap();
            let sub_manifest_text = resp.text().await.unwrap();
            
            // Extract the first segment URL
            let mut segment_url = String::new();
            for line in sub_manifest_text.lines() {
                if line.starts_with("https://") {
                    segment_url = line.to_string();
                    break;
                }
            }
            assert!(!segment_url.is_empty(), "No segment URL found");
            println!("Segment URL: {}", segment_url);
            
            // Let's try fetching the segment using different local IP bindings and User-Agents
            let ip_addresses = vec![
                None, // default
                Some("2001:db8::1"),
                Some("2001:db8::2"),
            ];
            
            let user_agents = vec![
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/70.0.3513.0 Safari/537.36",
                "com.google.ios.youtube/19.29.1 (iPhone16,2; U; CPU iOS 17_5_1 like Mac OS X;)",
            ];
            
            for ip_str in ip_addresses {
                for &ua in &user_agents {
                    let mut builder = reqwest::Client::builder().user_agent(ua);
                    if let Some(ip) = ip_str {
                        if let Ok(addr) = ip.parse::<std::net::IpAddr>() {
                            builder = builder.local_address(addr);
                        }
                    }
                    
                    let test_client = match builder.build() {
                        Ok(c) => c,
                        Err(e) => {
                            println!("Failed to build client for IP {:?}: {}", ip_str, e);
                            continue;
                        }
                    };
                    
                    let res = test_client.get(&segment_url)
                        .header("Referer", "https://www.youtube.com/")
                        .header("Origin", "https://www.youtube.com")
                        .send()
                        .await;
                    
                    match res {
                        Ok(r) => {
                            println!("With IP {:?}, UA {}: Status {}", ip_str, &ua[..24], r.status());
                            if r.status() == 403 {
                                println!("  Headers:");
                                for (name, value) in r.headers() {
                                    println!("    {}: {:?}", name, value);
                                }
                            }
                        }
                        Err(e) => {
                            println!("With IP {:?}, UA {}: Error {}", ip_str, &ua[..24], e);
                        }
                    }
                }
            }
        });
    }

    /// Network probe (Go `probe_test.go::TestProbeResolution`). `#[ignore]`d so
    /// the offline gate stays green — YouTube extraction is flaky and the spine
    /// is validated by the deterministic unit tests. Run with:
    /// `cargo test -p clawdpanel-media --ignored -- --nocapture`.
    #[test]
    #[ignore = "network: dump raw formats for debugging"]
    fn dump_formats() {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let video = Video::new("4xDzrJKXOOY").unwrap();
            match video.get_info().await {
                Ok(info) => {
                    eprintln!("dash={:?} hls={:?}", info.dash_manifest_url.as_ref(), info.hls_manifest_url.as_ref());
                    if let Some(hls_url) = info.hls_manifest_url {
                        let client = reqwest::Client::new();
                        let resp = client.get(&hls_url).send().await.unwrap();
                        let text = resp.text().await.unwrap();
                        // Find the first URL in the manifest
                        if let Some(pos) = text.find("https://") {
                            let url_end = text[pos..].find('\n').unwrap_or(text[pos..].len());
                            let sub_url = text[pos..pos + url_end].trim();
                            eprintln!("Sub-playlist URL: {}", sub_url);
                            let sub_resp = client.get(sub_url).send().await.unwrap();
                            let sub_text = sub_resp.text().await.unwrap();
                            eprintln!("Sub-playlist Content:\n{}", sub_text);
                        }
                    }
                }
                Err(e) => eprintln!("get_info error: {e}"),
            }
        });
    }

    /// The first video is short enough for the memory, the second one is not.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "network, and needs yt-dlp"]
    async fn plays_ordinary_videos() {
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        for (id, fits) in [("dQw4w9WgXcQ", true), ("BGXOYfZMR0w", false)] {
            let started = Instant::now();
            let track = resolver.resolve(id, true).await.unwrap();
            assert!(!track.is_live && track.url.contains("/stream?id="), "{id}");
            println!("STATION {id} resolved in {:?}", started.elapsed());
            for range in ["bytes=0-1023", "bytes=1000000-1001023"] {
                let request = reqwest::Client::new().get(&track.url).header(header::RANGE, range);
                let answer = request.send().await.unwrap();
                assert_eq!(answer.status(), StatusCode::PARTIAL_CONTENT, "{id} {range}");
                assert_eq!(answer.bytes().await.unwrap().len(), 1024, "{id} {range}");
            }
            let cache = resolver.byte_cache.lock().get(id).unwrap();
            while !cache.is_over() && started.elapsed() < Duration::from_secs(90) {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            assert!(cache.is_over(), "{id}");
            let size = cache.complete_snapshot().map(|(track, ..)| track.len());
            println!("STATION {id} in memory: {size:?} after {:?}", started.elapsed());
            assert_eq!(size.is_some(), fits, "{id}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "network, and needs yt-dlp"]
    async fn a_newer_video_stops_the_search_for_an_older_one() {
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        let older = {
            let resolver = resolver.clone();
            tokio::spawn(async move { resolver.resolve("BGXOYfZMR0w", true).await })
        };
        while resolver.ytdlp.try_lock().is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let newer = resolver.resolve("dQw4w9WgXcQ", true).await.unwrap();
        assert!(newer.url.ends_with("dQw4w9WgXcQ"));
        let error = older.await.unwrap().unwrap_err().0;
        assert!(error.contains("another video"), "{error}");
    }

    /// A long track is read as slowly as it plays, so its answer takes longer than any
    /// other one.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_ordinary_track_may_take_longer_than_other_answers() {
        let app = Router::new().fallback(|| async {
            let parts = futures_util::stream::unfold(0, |part| async move {
                if part == 3 {
                    return None;
                }
                tokio::time::sleep(ANSWER_TIMEOUT / 2).await;
                Some((Ok::<_, std::io::Error>("sound"), part + 1))
            });
            Body::from_stream(parts)
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        resolver.store_track("a", &ResolvedTrack { url, is_live: false });
        let vc = VideoCache::new(CancellationToken::new());
        let answer = resolver.passthrough(&HeaderMap::new(), "a", vc).await;
        let body = axum::body::to_bytes(answer.into_body(), 100).await.unwrap();
        assert_eq!(body, "soundsoundsound");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_address_is_replaced_once() {
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = {
            let (resolver, asked, base) = (resolver.clone(), asked.clone(), base.clone());
            Router::new().fallback(move |uri: axum::http::Uri| {
                let (resolver, asked, base) = (resolver.clone(), asked.clone(), base.clone());
                async move {
                    let path = uri.path().to_string();
                    asked.lock().push(path.clone());
                    // Stands in for yt-dlp: the next address is there when the old one is refused.
                    let next = match path.as_str() {
                        "/refused" => "/good",
                        "/refused-1" => "/refused-2",
                        "/refused-2" => "/good",
                        "/refused-last" => return error_response(StatusCode::FORBIDDEN, ""),
                        _ => return Response::new(Body::from("sound")),
                    };
                    resolver.store_track("a", &ResolvedTrack { url: format!("{base}{next}"), is_live: false });
                    error_response(StatusCode::FORBIDDEN, "")
                }
            })
        };
        tokio::spawn(async move { axum::serve(listener, app).await });

        for (first, status, requests) in [
            ("/refused", StatusCode::OK, vec!["/refused", "/good"]),
            ("/refused-1", StatusCode::FORBIDDEN, vec!["/refused-1", "/refused-2"]),
            // No new address: "a" is no id that yt-dlp is started for.
            ("/refused-last", StatusCode::BAD_GATEWAY, vec!["/refused-last"]),
        ] {
            asked.lock().clear();
            resolver.store_track("a", &ResolvedTrack { url: format!("{base}{first}"), is_live: false });
            let vc = VideoCache::new(CancellationToken::new());
            let answer = resolver.passthrough(&HeaderMap::new(), "a", vc).await;
            assert_eq!(answer.status(), status, "{first}");
            assert_eq!(*asked.lock(), requests, "{first}");
        }
        assert!(resolver.cached_track("a").is_none(), "the refused address is kept");
    }

    #[tokio::test]
    #[ignore]
    async fn test_playlist_expand_live() {
        let url = "https://www.youtube.com/playlist?list=PLLvWV__Bn2_PwR92FfrxjsZCAM7zyxzze";
        let opts = PlaylistSearchOptions { fetch_all: true, ..Default::default() };
        let res = Playlist::get(url, Some(&opts)).await;
        match res {
            Ok(playlist) => {
                println!("Playlist ID: {}", playlist.id);
                println!("Playlist Name: {}", playlist.name);
                println!("Videos count: {}", playlist.videos.len());
                for video in playlist.videos.iter().take(5) {
                    println!("  Video: {} - {}", video.id, video.title);
                }
            }
            Err(e) => {
                panic!("Playlist::get failed: {:?}", e);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "network: YouTube channel pages and live streams"]
    async fn finds_and_resolves_every_default_station() {
        let resolver = YtdlResolver::new(Handle::current()).unwrap();
        // The first two are the ids of 2.2.13 and older, which are dead.
        let ids = ["YmQ7jRgf4f0", "X4VbdwhkE10", "4xDzrJKXOOY", "A8jDx9TLMQc"];
        let tasks = ids.map(|id| {
            let resolver = resolver.clone();
            tokio::spawn(async move {
                let started = Instant::now();
                let now = resolver.find_on_channel(channel::known(id).unwrap()).await.unwrap();
                println!("STATION {id} is {now:?}, found in {:?}", started.elapsed());
                let track = resolver.resolve(&now.expect("not live"), true).await.unwrap();
                // Only a live stream has a window to serve.
                assert!(track.url.contains("/dash?id="), "{id}: {}", track.url);
                let window = resolver.http.get(&track.url).send().await.unwrap();
                assert!(window.status().is_success(), "{id}: {}", window.status());
            })
        });
        for task in tasks {
            task.await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "network: live YouTube extraction; hardcoded live id rotates"]
    async fn test_print_staticized_manifest() {
        let resolver = YtdlResolver::new(tokio::runtime::Handle::current()).unwrap();
        let track = resolver.resolve("4xDzrJKXOOY", true).await.unwrap();
        println!("Resolved track URL: {}", track.url);

        let client = reqwest::Client::new();
        let resp = client.get(&track.url).send().await.unwrap();
        let body = resp.text().await.unwrap();
        println!("Staticized Manifest Body:\n{}", body);
    }
}
