//! Parallel, hash-verified downloads. Files whose SHA-1 already matches are skipped,
//! so re-running an install only fetches what changed.

use crate::progress::{report, ProgressFn};
use crate::{Error, Result};
use futures_util::{stream, StreamExt};
use sha1::{Digest, Sha1};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

const PARALLEL: usize = 16;
const RETRIES: usize = 3;

#[derive(Debug, Clone)]
pub struct Download {
    pub url: String,
    pub dest: PathBuf,
    pub sha1: Option<String>,
}

pub fn sha1_hex(bytes: &[u8]) -> String {
    hex::encode(Sha1::digest(bytes))
}

pub async fn sha1_file(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<String> {
        use std::io::Read;
        let mut f = std::fs::File::open(&path)?;
        let mut h = Sha1::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok(hex::encode(h.finalize()))
    })
    .await
    .map_err(|e| Error::other(e.to_string()))?
}

/// True if `path` exists and (when a hash is given) matches it.
pub async fn is_valid(path: &Path, sha1: Option<&str>) -> bool {
    if !path.is_file() {
        return false;
    }
    match sha1 {
        None => true,
        Some(want) => sha1_file(path)
            .await
            .map(|got| got.eq_ignore_ascii_case(want))
            .unwrap_or(false),
    }
}

/// Only transient HTTP failures (408, 429, 5xx) are worth retrying; permanent 4xx
/// responses (403/404) fail immediately instead of burning backoff delays.
fn should_retry_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn is_retryable(err: &reqwest::Error) -> bool {
    err.status().is_none_or(should_retry_status)
}

pub async fn fetch_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let mut last = None;
    for attempt in 0..RETRIES {
        match client
            .get(url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
        {
            Ok(resp) => match resp.bytes().await {
                Ok(b) => return Ok(b.to_vec()),
                Err(e) => {
                    if !is_retryable(&e) {
                        return Err(e.into());
                    }
                    last = Some(e);
                }
            },
            Err(e) => {
                if !is_retryable(&e) {
                    return Err(e.into());
                }
                last = Some(e);
            }
        }
        if attempt + 1 < RETRIES {
            tokio::time::sleep(std::time::Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
    }
    Err(last.expect("at least one attempt").into())
}

pub async fn fetch_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T> {
    Ok(serde_json::from_slice(&fetch_bytes(client, url).await?)?)
}

/// Stream a single HTTP response straight to `tmp`, returning its lowercase SHA-1 hex digest.
async fn stream_to_file(client: &reqwest::Client, url: &str, tmp: &Path) -> Result<String> {
    let mut last = None;
    for attempt in 0..RETRIES {
        match client
            .get(url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
        {
            Ok(mut resp) => {
                let mut file = tokio::fs::File::create(tmp).await?;
                let mut hasher = Sha1::new();
                let mut stream_err = None;
                loop {
                    match resp.chunk().await {
                        Ok(Some(chunk)) => {
                            hasher.update(&chunk);
                            if let Err(e) = file.write_all(&chunk).await {
                                drop(file);
                                let _ = tokio::fs::remove_file(tmp).await;
                                return Err(e.into());
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            stream_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = stream_err {
                    drop(file);
                    let _ = tokio::fs::remove_file(tmp).await;
                    if !is_retryable(&e) {
                        return Err(e.into());
                    }
                    last = Some(e);
                } else {
                    if let Err(e) = file.flush().await {
                        drop(file);
                        let _ = tokio::fs::remove_file(tmp).await;
                        return Err(e.into());
                    }
                    return Ok(hex::encode(hasher.finalize()));
                }
            }
            Err(e) => {
                if !is_retryable(&e) {
                    return Err(e.into());
                }
                last = Some(e);
            }
        }
        if attempt + 1 < RETRIES {
            tokio::time::sleep(std::time::Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
    }
    Err(last.expect("at least one attempt").into())
}

/// Download one file unless it is already present and valid.
pub async fn download_one(client: &reqwest::Client, d: &Download) -> Result<()> {
    if is_valid(&d.dest, d.sha1.as_deref()).await {
        return Ok(());
    }
    if let Some(dir) = d.dest.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    // Stream to a temp file then rename, so a crash never leaves a half-written jar and large
    // files aren't buffered in memory. The temp name keeps the whole file name (`a.json.part`,
    // `a.toml.part`): files that differ only in extension download in parallel and must not share one.
    let tmp = part_path(&d.dest);
    let got = stream_to_file(client, &d.url, &tmp).await?;
    if let Some(want) = &d.sha1 {
        if !got.eq_ignore_ascii_case(want) {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(Error::HashMismatch {
                url: d.url.clone(),
                expected: want.clone(),
                actual: got,
            });
        }
    }
    if let Err(e) = tokio::fs::rename(&tmp, &d.dest).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    Ok(())
}

/// Download many files in parallel, reporting progress per finished file.
pub async fn download_all(
    client: &reqwest::Client,
    items: Vec<Download>,
    stage: &str,
    progress: &ProgressFn,
) -> Result<()> {
    let total = items.len() as u64;
    let done = Arc::new(AtomicU64::new(0));
    report(progress, stage, 0, total);

    let results: Vec<Result<()>> = stream::iter(items)
        .map(|d| {
            let done = done.clone();
            let progress = progress.clone();
            async move {
                let r = download_one(client, &d).await;
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                report(&progress, stage, n, total);
                r
            }
        })
        .buffer_unordered(PARALLEL)
        .collect()
        .await;

    results.into_iter().collect()
}

/// `dir/name.ext` -> `dir/name.ext.<pid>.<seq>.part`.
fn part_path(dest: &std::path::Path) -> std::path::PathBuf {
    crate::paths::unique_part_path(dest)
}

#[cfg(test)]
mod part_tests {
    use super::*;
    use reqwest::StatusCode;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn temp_names_keep_the_extension_and_are_unique() {
        let a = part_path(std::path::Path::new("config/example.json"));
        let b = part_path(std::path::Path::new("config/example.toml"));
        let a2 = part_path(std::path::Path::new("config/example.json"));
        assert_ne!(a, b);
        assert_ne!(a, a2);
        assert!(a.to_string_lossy().contains("example.json."));
        assert!(a.to_string_lossy().ends_with(".part"));
    }

    #[test]
    fn only_transient_http_statuses_retry() {
        assert!(!should_retry_status(StatusCode::NOT_FOUND));
        assert!(!should_retry_status(StatusCode::FORBIDDEN));
        assert!(!should_retry_status(StatusCode::BAD_REQUEST));
        assert!(should_retry_status(StatusCode::REQUEST_TIMEOUT));
        assert!(should_retry_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(should_retry_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(should_retry_status(StatusCode::SERVICE_UNAVAILABLE));
    }

    async fn serve_responses(responses: Vec<&'static str>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        tokio::spawn(async move {
            for resp in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/item"), hits)
    }

    #[tokio::test]
    async fn permanent_404_does_not_retry() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (url, hits) = serve_responses(vec![
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        ])
        .await;
        assert!(fetch_bytes(&client, &url).await.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let dir = tempfile::tempdir().unwrap();
        let (url2, hits2) = serve_responses(vec![
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        ])
        .await;
        let dest = dir.path().join("missing.jar");
        let job = Download {
            url: url2,
            dest: dest.clone(),
            sha1: None,
        };
        assert!(download_one(&client, &job).await.is_err());
        assert_eq!(hits2.load(Ordering::SeqCst), 1);
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn transient_503_retries_and_verifies_hash() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let body = b"hello world";
        let (url, hits) = serve_responses(vec![
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world",
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("mod.jar");
        let job = Download {
            url,
            dest: dest.clone(),
            sha1: Some(sha1_hex(body)),
        };
        download_one(&client, &job).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::read(&dest).unwrap(), body);
    }
}
