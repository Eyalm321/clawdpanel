//! Which addresses the local proxy takes: requests for itself, streams from YouTube.

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use reqwest::redirect::Policy;
use reqwest::Url;

/// YouTube serves every manifest and every segment from a name under this one.
const STREAM_DOMAIN: &str = ".googlevideo.com";
const MAX_REDIRECTS: usize = 5;

/// The first part of every path of the proxy, new at every start: 128 random bits.
pub fn new_key() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Lets a request through that names the proxy itself (`own`, as "address:port") as
/// its host. The player always does.
pub async fn only_own_host(State(own): State<String>, request: Request, next: Next) -> Response {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    match (hosts.next(), hosts.next()) {
        (Some(host), None) if host.as_bytes() == own.as_bytes() => next.run(request).await,
        _ => StatusCode::FORBIDDEN.into_response(),
    }
}

/// Whether `url` is an https address of the servers that YouTube streams from.
pub fn is_stream(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| is_stream_url(&url))
}

fn is_stream_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.domain().is_some_and(|host| host.ends_with(STREAM_DOMAIN))
}

/// Follows a redirect only to another stream address.
pub fn stream_redirects() -> Policy {
    Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if is_stream_url(attempt.url()) {
            attempt.follow()
        } else {
            attempt.error("redirect to an address that is not a stream")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_addresses_of_the_stream_servers_are_streams() {
        for good in [
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/id/a.1/file/index.m3u8",
            "https://rr1---sn-abc.googlevideo.com/videoplayback/id/a.1/sq/7/lmt/8",
            "https://rr1---sn-abc.googlevideo.com:443/videoplayback?id=a",
        ] {
            assert!(is_stream(good), "{good}");
        }
        for bad in [
            "http://rr1---sn-abc.googlevideo.com/videoplayback",
            "https://rr1---sn-abc.googlevideo.com:8443/videoplayback",
            "https://name@rr1---sn-abc.googlevideo.com/videoplayback",
            "https://rr1---sn-abc.googlevideo.com@example.com/videoplayback",
            "https://rr1---sn-abc.googlevideo.com.example.com/videoplayback",
            "https://notgooglevideo.com/videoplayback",
            "https://example.com/.googlevideo.com",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://203.0.113.5/",
            "http://127.0.0.1:80/",
            "file:///etc/hosts",
            "",
        ] {
            assert!(!is_stream(bad), "{bad}");
        }
    }

    #[test]
    fn every_start_has_its_own_key() {
        let (one, two) = (new_key(), new_key());
        assert_eq!((one.len(), two.len()), (32, 32));
        assert_ne!(one, two);
    }
}
