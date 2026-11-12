//! Tests for the multi-source scheduler. They use local TCP servers so the
//! dead-source behaviour is deterministic and does not touch the network.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use syncraft_core::download::ResolvedFile;
use syncraft_core::download::downloader::{Downloader, DownloaderConfig};
use syncraft_core::progress::{ChannelProgress, ProgressEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn fast_config() -> DownloaderConfig {
    DownloaderConfig {
        max_files: 1,
        threads_per_file: 4,
        min_split_size: 64 * 1024,
        chunk_size: 64 * 1024,
        connect_timeout: Duration::from_millis(200),
        idle_timeout: Duration::from_millis(200),
        request_timeout: Duration::from_millis(400),
        speed_grace: Duration::from_millis(100),
        min_speed: 1,
        retry: 1,
        source_failure_threshold: 1,
        proxy: None,
    }
}

/// A minimal HTTP/1.1 server with `Range` support.
async fn spawn_file_server(data: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let data = data.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let mut range = None;
                for line in request.lines() {
                    if let Some(value) = line
                        .strip_prefix("Range: bytes=")
                        .or_else(|| line.strip_prefix("range: bytes="))
                    {
                        range = Some(value.trim().to_string());
                    }
                }
                let total = data.len();
                let (start, end) = if let Some(range) = range {
                    let (start, end) = range.split_once('-').unwrap();
                    let start = start.parse::<usize>().unwrap_or(0);
                    let end = end.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                    (start, end)
                } else {
                    (0, total - 1)
                };
                let slice = &data[start..=end];
                let header = if start != 0 || end != total - 1 {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        slice.len()
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    )
                };
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(slice).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}/file.bin"), handle)
}

/// Accepts connections and never answers, simulating a dead mirror.
async fn spawn_dead_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            held.push(stream);
        }
    });
    (format!("http://127.0.0.1:{port}/dead.bin"), handle)
}

/// Returns 429 for the first `failures` requests (without `Retry-After`), then
/// serves the file. Reproduces the transient BMCLAPI rate limit.
async fn spawn_rate_limited_server(
    data: Vec<u8>,
    failures: usize,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(AtomicUsize::new(0));
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let data = data.clone();
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                if seen.fetch_add(1, Ordering::SeqCst) < failures {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                    return;
                }

                let mut range = None;
                for line in request.lines() {
                    if let Some(value) = line
                        .strip_prefix("Range: bytes=")
                        .or_else(|| line.strip_prefix("range: bytes="))
                    {
                        range = Some(value.trim().to_string());
                    }
                }
                let total = data.len();
                let (start, end) = if let Some(range) = range {
                    let (start, end) = range.split_once('-').unwrap();
                    let start = start.parse::<usize>().unwrap_or(0);
                    let end = end.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                    (start, end)
                } else {
                    (0, total - 1)
                };
                let slice = &data[start..=end];
                let header = if start != 0 || end != total - 1 {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        slice.len()
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    )
                };
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(slice).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}/rate.bin"), handle)
}

fn file(urls: Vec<String>, path: std::path::PathBuf, size: usize) -> ResolvedFile {
    ResolvedFile {
        url: Some(urls),
        path,
        sha1: None,
        size: Some(size),
    }
}

#[tokio::test]
async fn split_download_abandons_the_dead_source() {
    let data: Vec<u8> = (0..512 * 1024).map(|index| (index % 251) as u8).collect();
    let (dead, dead_server) = spawn_dead_server().await;
    let (good, good_server) = spawn_file_server(data.clone()).await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("split.bin");
    let target = file(vec![dead, good], path.clone(), data.len());

    let downloader = Downloader::new(fast_config()).unwrap();
    let started = std::time::Instant::now();
    downloader
        .ensure_one(&target, None, "split.bin")
        .await
        .unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "download waited on the dead source: {:?}",
        started.elapsed()
    );
    dead_server.abort();
    good_server.abort();
}

#[tokio::test]
async fn single_stream_races_past_the_dead_source() {
    let data: Vec<u8> = (0..32 * 1024).map(|index| (index % 251) as u8).collect();
    let (dead, dead_server) = spawn_dead_server().await;
    let (good, good_server) = spawn_file_server(data.clone()).await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("single.bin");
    let target = file(vec![dead, good], path.clone(), data.len());

    let mut config = fast_config();
    // Force the single-stream path even though the size is known.
    config.min_split_size = u64::MAX;
    let downloader = Downloader::new(config).unwrap();
    let started = std::time::Instant::now();
    downloader
        .ensure_one(&target, None, "single.bin")
        .await
        .unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "single-stream download waited on the dead source: {:?}",
        started.elapsed()
    );
    dead_server.abort();
    good_server.abort();
}

#[tokio::test]
async fn explicit_proxy_is_used() {
    let data: Vec<u8> = (0..32 * 1024).map(|index| (index % 251) as u8).collect();
    // The "proxy" answers any request with the file, so a successful download
    // proves traffic went through it instead of the unreachable target.
    let (proxy, proxy_server) = spawn_file_server(data.clone()).await;
    let proxy = proxy.replace("http://", "").replace("/file.bin", "");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("proxied.bin");
    // `.invalid` never resolves, so success can only come through the proxy.
    let target = file(
        vec!["http://syncraft.invalid/file.bin".into()],
        path.clone(),
        data.len(),
    );

    let mut config = fast_config();
    config.min_split_size = u64::MAX;
    config.proxy = Some(format!("http://{proxy}"));
    let downloader = Downloader::new(config).unwrap();
    downloader
        .ensure_one(&target, None, "proxied.bin")
        .await
        .unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), data);
    proxy_server.abort();
}

#[tokio::test]
async fn rate_limited_source_is_retried() {
    let data: Vec<u8> = (0..32 * 1024).map(|index| (index % 251) as u8).collect();
    let (url, server) = spawn_rate_limited_server(data.clone(), 1).await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retry.bin");
    let target = file(vec![url], path.clone(), data.len());

    let mut config = fast_config();
    config.min_split_size = u64::MAX;
    let downloader = Downloader::new(config).unwrap();
    downloader
        .ensure_one(&target, None, "retry.bin")
        .await
        .unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), data);
    server.abort();
}

#[tokio::test]
async fn channel_progress_reports_the_full_lifecycle() {
    let data: Vec<u8> = (0..32 * 1024).map(|index| (index % 251) as u8).collect();
    let (url, server) = spawn_file_server(data.clone()).await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("progress.bin");
    let target = file(vec![url], path.clone(), data.len());

    let mut config = fast_config();
    config.min_split_size = u64::MAX;
    let downloader = Downloader::new(config).unwrap();
    let (progress, mut events) = ChannelProgress::with_interval(Duration::ZERO);
    downloader
        .ensure_one(
            &target,
            Some(&progress as &dyn syncraft_core::progress::Progress),
            "progress.bin",
        )
        .await
        .unwrap();

    let mut started = false;
    let mut saw_progress = false;
    let mut finished = false;
    while let Ok(event) = events.try_recv() {
        match event {
            ProgressEvent::FileStarted { id, size } => {
                assert_eq!(id, "progress.bin");
                assert_eq!(size, data.len() as u64);
                started = true;
            }
            ProgressEvent::FileProgress {
                downloaded, total, ..
            } => {
                assert_eq!(total, data.len() as u64);
                assert!(downloaded > 0);
                saw_progress = true;
            }
            ProgressEvent::FileFinished { id } => {
                assert_eq!(id, "progress.bin");
                finished = true;
            }
            _ => {}
        }
    }
    assert!(started && saw_progress && finished);
    server.abort();
}

#[tokio::test]
async fn file_start_is_emitted_only_for_files_that_actually_download() {
    let data: Vec<u8> = (0..16 * 1024).map(|index| (index % 251) as u8).collect();
    let (url, server) = spawn_file_server(data.clone()).await;

    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("existing.bin");
    std::fs::write(&existing, &data).unwrap();
    let missing = dir.path().join("missing.bin");

    let files = [
        file(vec![url.clone()], existing, data.len()),
        file(vec![url], missing, data.len()),
    ];

    let mut config = fast_config();
    config.min_split_size = u64::MAX;
    let downloader = Downloader::new(config).unwrap();
    let (progress, mut events) = ChannelProgress::with_interval(Duration::ZERO);
    downloader
        .ensure_all(
            files.iter(),
            Some(&progress as &dyn syncraft_core::progress::Progress),
        )
        .await
        .unwrap();

    let mut started = Vec::new();
    let mut files_done = 0;
    while let Ok(event) = events.try_recv() {
        match event {
            ProgressEvent::FileStarted { id, .. } => started.push(id),
            ProgressEvent::FilesDone { done, .. } => files_done = done,
            _ => {}
        }
    }
    assert_eq!(started, vec!["missing.bin".to_string()]);
    assert_eq!(files_done, 2);
    server.abort();
}

#[tokio::test]
async fn truncated_file_is_not_treated_as_installed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.bin");
    std::fs::write(&path, b"short").unwrap();
    let target = ResolvedFile {
        url: None,
        path,
        sha1: None,
        size: Some(1024),
    };
    assert!(!target.verified().await.unwrap());
}
