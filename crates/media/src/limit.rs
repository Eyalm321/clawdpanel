//! Reads an answer from the network without letting it fill the memory.

use bytes::{Bytes, BytesMut};

use crate::error::{Error, Result};

/// Far above everything the radio asks for: a channel page and a live manifest are a
/// few MB at most, a segment of sound is about 0.1 MB.
pub const MAX_ANSWER: usize = 16 * 1024 * 1024;

/// The body of `answer`, or an error once it is larger than `max` bytes. The stated
/// length is not enough to go by: it may be missing or wrong.
pub async fn body(mut answer: reqwest::Response, max: usize) -> Result<Bytes> {
    let mut body = BytesMut::new();
    // The address stays out of the text: it is signed and names the user's own IP.
    while let Some(part) = answer.chunk().await.map_err(|e| Error::new(e.without_url().to_string()))? {
        if part.len() > max - body.len() {
            return Err(Error::new(format!("the answer is larger than {max} bytes")));
        }
        body.extend_from_slice(&part);
    }
    Ok(body.freeze())
}

/// The body of `answer` as text; see [`body`].
pub async fn text(answer: reqwest::Response, max: usize) -> Result<String> {
    Ok(String::from_utf8_lossy(&body(answer, max).await?).into_owned())
}

/// What a server says about an error, which may be a whole page.
pub async fn error_text(answer: reqwest::Response) -> String {
    text(answer, 64 * 1024).await.unwrap_or_else(|_| "failed to read body".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(parts: &[&'static str]) -> reqwest::Response {
        let parts: Vec<std::io::Result<&'static str>> = parts.iter().map(|p| Ok(*p)).collect();
        let body = reqwest::Body::wrap_stream(futures_util::stream::iter(parts));
        axum::http::Response::new(body).into()
    }

    #[tokio::test]
    async fn an_answer_up_to_the_limit_is_read_whole() {
        assert_eq!(body(answer(&["abc", "def"]), 6).await.unwrap(), "abcdef");
        assert_eq!(body(answer(&[]), 0).await.unwrap(), "");
    }

    #[tokio::test]
    async fn a_larger_answer_is_an_error() {
        for parts in [&["abc", "def"][..], &["abcdef"][..]] {
            let error = body(answer(parts), 5).await.unwrap_err().0;
            assert!(error.contains("larger than 5 bytes"), "{error}");
        }
    }

    #[tokio::test]
    async fn an_error_page_is_read_up_to_a_limit() {
        assert_eq!(error_text(answer(&["not ", "found"])).await, "not found");
        let page: &'static str = "x".repeat(64 * 1024 + 1).leak();
        assert_eq!(error_text(answer(&[page])).await, "failed to read body");
    }
}
