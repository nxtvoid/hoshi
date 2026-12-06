//! Downloading a provider's release into hoshi's home: looking it up, fetching it whole and
//! checked, and moving it in place.

use crate::updater::UpdateFailure;
use hoshi_core::{ProviderUpdateFailure, UpdateStep};
use serde_json::Value;
use sha2::{Digest, Sha512};
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45 * 60);
/// How long a download may go without a byte before it fails.
const DOWNLOAD_STALL: Duration = Duration::from_secs(60);
const CANCEL_POLL: Duration = Duration::from_millis(100);
/// Above the largest release a provider downloads; Codex's are about 200 MB packed.
const MAX_DOWNLOAD_BYTES: u64 = 1024 * 1024 * 1024;

pub(crate) fn get_json(url: &str) -> Option<Value> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(LOOKUP_TIMEOUT))
        .build()
        .into();
    let text = agent
        .get(url)
        .call()
        .ok()?
        .body_mut()
        .read_to_string()
        .ok()?;
    serde_json::from_str(&text).ok()
}

pub(crate) fn failure(reason: ProviderUpdateFailure) -> UpdateFailure {
    UpdateFailure {
        reason,
        output: None,
    }
}

pub(crate) fn write_failed(_: io::Error) -> UpdateFailure {
    failure(ProviderUpdateFailure::WriteFailed)
}

pub(crate) fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    format!("{}-{nanos}", std::process::id())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The system can hold a binary that just ran for a moment after it exits.
pub(crate) fn rename_with_retries(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) if attempt >= 20 => return Err(error),
            Err(_) => {
                attempt += 1;
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Downloads `url` to `archive`, checked against `sha512`. The body is read on a thread of its
/// own, so a cancel or a connection that stops sending ends the download at once.
pub(crate) fn download(
    url: &str,
    sha512: &[u8],
    archive: &Path,
    cancel: &AtomicBool,
    step: &mut impl FnMut(UpdateStep),
) -> Result<(), UpdateFailure> {
    download_with(url, sha512, archive, cancel, step, DOWNLOAD_STALL)
}

fn download_with(
    url: &str,
    sha512: &[u8],
    archive: &Path,
    cancel: &AtomicBool,
    step: &mut impl FnMut(UpdateStep),
    stall: Duration,
) -> Result<(), UpdateFailure> {
    let download_failed = || failure(ProviderUpdateFailure::DownloadFailed);
    if cancel.load(Ordering::SeqCst) {
        return Err(failure(ProviderUpdateFailure::Cancelled));
    }
    let (sender, received) = mpsc::sync_channel(4);
    let url = url.to_owned();
    thread::spawn(move || fetch(&url, &sender, stall));
    let mut file = None;
    let mut hash = Sha512::new();
    let (mut downloaded, mut shown, mut total) = (0u64, None, None);
    let mut heard = Instant::now();
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(failure(ProviderUpdateFailure::Cancelled));
        }
        let chunk = match received.recv_timeout(CANCEL_POLL) {
            Ok(chunk) => chunk,
            Err(mpsc::RecvTimeoutError::Timeout) if heard.elapsed() < stall => continue,
            Err(_) => return Err(download_failed()),
        };
        heard = Instant::now();
        let bytes = match chunk {
            Chunk::Started { length } => {
                total = length;
                file = Some(fs::File::create(archive).map_err(write_failed)?);
                continue;
            }
            Chunk::Bytes(bytes) => bytes,
            Chunk::Ended => break,
            Chunk::Failed => return Err(download_failed()),
        };
        let Some(file) = file.as_mut() else {
            return Err(download_failed());
        };
        hash.update(&bytes);
        file.write_all(&bytes).map_err(write_failed)?;
        downloaded += bytes.len() as u64;
        let percent = percent(downloaded, total);
        if percent.is_some() && percent != shown {
            shown = percent;
            step(UpdateStep::Downloading { percent });
        }
    }
    let mut file = file.ok_or_else(download_failed)?;
    file.flush().map_err(write_failed)?;
    if hash.finalize().as_slice() != sha512 {
        return Err(failure(ProviderUpdateFailure::VerifyFailed));
    }
    Ok(())
}

/// What the thread reading a download hands on.
enum Chunk {
    Started { length: Option<u64> },
    Bytes(Vec<u8>),
    Ended,
    Failed,
}

/// Reads `url` into `chunks` until it ends, fails, goes `stall` without a byte or nobody takes
/// them any more.
fn fetch(url: &str, chunks: &mpsc::SyncSender<Chunk>, stall: Duration) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(stall))
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .build()
        .into();
    let Ok(mut response) = agent.get(url).call() else {
        let _ = chunks.send(Chunk::Failed);
        return;
    };
    let length = response.body().content_length();
    if chunks.send(Chunk::Started { length }).is_err() {
        return;
    }
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD_BYTES)
        .reader();
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let chunk = match reader.read(&mut buffer) {
            Ok(0) => Chunk::Ended,
            Ok(read) => Chunk::Bytes(buffer[..read].to_vec()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => Chunk::Failed,
        };
        let last = !matches!(chunk, Chunk::Bytes(_));
        if chunks.send(chunk).is_err() || last {
            return;
        }
    }
}

fn percent(done: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|total| *total > 0)?;
    Some((done.min(total) * 100 / total) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_download_stops_before_writing_the_release() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        thread::spawn(move || {
            for request in server.incoming_requests() {
                let _ = request.respond(tiny_http::Response::from_data(b"release".to_vec()));
            }
        });
        let dir = std::env::temp_dir().join(format!("hoshi-download-{}", unique()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("release");
        let sha512 = Sha512::digest(b"release").to_vec();
        let url = format!("http://127.0.0.1:{port}/release");

        let cancelled = download(&url, &sha512, &file, &AtomicBool::new(true), &mut |_| {});
        assert_eq!(
            cancelled.unwrap_err().reason,
            ProviderUpdateFailure::Cancelled
        );
        download(&url, &sha512, &file, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"release");
        let _ = fs::remove_dir_all(dir);
    }

    /// Sends a few bytes, then nothing for a long while; the server may hold back the bytes
    /// until then.
    struct Hanging(bool);

    impl Read for Hanging {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if std::mem::replace(&mut self.0, true) {
                thread::sleep(Duration::from_secs(30));
                return Ok(0);
            }
            buffer[..4].copy_from_slice(b"part");
            Ok(4)
        }
    }

    fn hanging_server() -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        thread::spawn(move || {
            for request in server.incoming_requests() {
                thread::spawn(move || {
                    let response = tiny_http::Response::new(
                        200.into(),
                        Vec::new(),
                        Hanging(false),
                        Some(1024),
                        None,
                    );
                    let _ = request.respond(response);
                });
            }
        });
        format!("http://127.0.0.1:{port}/release")
    }

    #[test]
    fn a_download_that_hangs_stops_as_soon_as_it_is_cancelled() {
        let url = hanging_server();
        let dir = std::env::temp_dir().join(format!("hoshi-download-hung-{}", unique()));
        fs::create_dir_all(&dir).unwrap();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let cancelling = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            cancelling.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let ended = download(&url, &[0; 64], &dir.join("release"), &cancel, &mut |_| {});
        assert_eq!(ended.unwrap_err().reason, ProviderUpdateFailure::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(10));

        let started = Instant::now();
        let stalled = download_with(
            &url,
            &[0; 64],
            &dir.join("stalled"),
            &AtomicBool::new(false),
            &mut |_| {},
            Duration::from_millis(500),
        );
        assert_eq!(
            stalled.unwrap_err().reason,
            ProviderUpdateFailure::DownloadFailed
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_thread_reading_a_stalled_download_ends_once_it_stalls() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/release", listener.local_addr().unwrap());
        thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                thread::spawn(move || {
                    let mut request = [0u8; 1024];
                    let _ = stream.read(&mut request);
                    let _ =
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\npart");
                    let _ = stream.flush();
                    thread::sleep(Duration::from_secs(30));
                });
            }
        });
        let (sender, received) = mpsc::sync_channel(4);
        let started = Instant::now();
        fetch(&url, &sender, Duration::from_millis(500));
        assert!(started.elapsed() < Duration::from_secs(10));
        let chunks: Vec<Chunk> = received.try_iter().collect();
        assert!(matches!(chunks.first(), Some(Chunk::Started { .. })));
        assert!(matches!(chunks.last(), Some(Chunk::Failed)));
    }
}
