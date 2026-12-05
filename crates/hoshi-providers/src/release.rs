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
use std::thread;
use std::time::{Duration, SystemTime};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45 * 60);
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

pub(crate) fn download(
    url: &str,
    sha512: &[u8],
    archive: &Path,
    cancel: &AtomicBool,
    step: &mut impl FnMut(UpdateStep),
) -> Result<(), UpdateFailure> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .build()
        .into();
    let download_failed = |_| failure(ProviderUpdateFailure::DownloadFailed);
    let mut response = agent.get(url).call().map_err(download_failed)?;
    let total = response.body().content_length();
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD_BYTES)
        .reader();
    let mut file = fs::File::create(archive).map_err(write_failed)?;
    let mut hash = Sha512::new();
    let mut buffer = vec![0u8; 256 * 1024];
    let (mut downloaded, mut shown) = (0u64, None);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(failure(ProviderUpdateFailure::Cancelled));
        }
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(failure(ProviderUpdateFailure::DownloadFailed)),
        };
        hash.update(&buffer[..read]);
        file.write_all(&buffer[..read]).map_err(write_failed)?;
        downloaded += read as u64;
        let percent = percent(downloaded, total);
        if percent.is_some() && percent != shown {
            shown = percent;
            step(UpdateStep::Downloading { percent });
        }
    }
    file.flush().map_err(write_failed)?;
    if hash.finalize().as_slice() != sha512 {
        return Err(failure(ProviderUpdateFailure::VerifyFailed));
    }
    Ok(())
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
}
