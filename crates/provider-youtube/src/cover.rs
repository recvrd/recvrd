//! Cover art fetch from the public YouTube thumbnail hosts.

use std::time::Duration;

use async_trait::async_trait;
use common_structs::{ProviderId, TrackKey};
use recvrd_core::CoverFetcher;

/// Largest image the fetcher accepts.
const MAX_COVER_BYTES: usize = 5 * 1024 * 1024;
/// Smallest image the fetcher accepts. Smaller responses are placeholders.
const MIN_COVER_BYTES: usize = 1024;

/// Build the cover URLs for a YouTube track ID, best first.
pub fn cover_urls(track_id: &str) -> [String; 2] {
    ["maxresdefault", "hqdefault"]
        .map(|name| format!("https://i.ytimg.com/vi/{track_id}/{name}.jpg"))
}

/// Fetch covers from the public YouTube thumbnail hosts.
pub struct YoutubeCoverFetcher {
    client: reqwest::Client,
}

impl YoutubeCoverFetcher {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(concat!("recvrd/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self { client }
    }
}

impl Default for YoutubeCoverFetcher {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CoverFetcher for YoutubeCoverFetcher {
    async fn fetch(&self, key: &TrackKey) -> Option<Vec<u8>> {
        if key.provider != ProviderId::Youtube {
            return None;
        }
        let video_id = &key.id;
        for url in cover_urls(video_id) {
            let Ok(response) = self.client.get(url).send().await else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            let image = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("image/"));
            if !image {
                continue;
            }
            let Ok(bytes) = read_body_limited(response, MAX_COVER_BYTES).await else {
                continue;
            };
            if bytes.len() < MIN_COVER_BYTES {
                continue;
            }
            return Some(bytes);
        }
        None
    }
}

/// Read a response body without allocating more than `max_bytes`.
async fn read_body_limited(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(format!("response is larger than {max_bytes} bytes"));
    }
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response is larger than {max_bytes} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn cover_urls_try_the_large_image_first() {
        assert_eq!(
            cover_urls("dQw4w9WgXcQ"),
            [
                "https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg".to_string(),
                "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn read_body_limited_rejects_a_body_over_the_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd",
                )
                .await;
        });
        let response = reqwest::Client::new()
            .get(format!("http://{address}/cover.jpg"))
            .send()
            .await
            .unwrap();

        let error = read_body_limited(response, 3).await.unwrap_err();

        assert!(error.contains("larger than"), "{error}");
        handle.await.unwrap();
    }
}
