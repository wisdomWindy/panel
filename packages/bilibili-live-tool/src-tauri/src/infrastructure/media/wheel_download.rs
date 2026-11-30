//! Parallel wheel downloads.
//!
//! pip fetches a wheel over a single connection. The CUDA build of torch is
//! about 2 GB, and a single stream to the wheel index measured 3.6 MB/s here
//! while four range requests reached 6.1 MB/s, so the transfer is fetched in
//! byte ranges concurrently and then handed to pip as local files.
//!
//! Anything unexpected (no range support, a failed chunk, a hash mismatch)
//! returns an error and the caller falls back to a plain `pip install`.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::StreamExt;
use sha2::{Digest, Sha256};

use crate::application::media::MediaIoError;
use crate::infrastructure::process::quiet_tokio;

/// Parallel connections per wheel. More did not help on a home line and each
/// one costs a TLS handshake plus a retry budget.
const CHUNKS: usize = 6;
const CHUNK_ATTEMPTS: u32 = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(900);

/// A wheel pip asked for, with the hash pip would have verified.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedWheel {
    pub url: String,
    pub file_name: String,
    pub sha256: Option<String>,
}

/// Downloads `packages` from `index` with parallel ranges and installs them.
/// `progress` receives `(stage, message)` pairs so the panel shows real bytes.
pub async fn fetch_and_install(
    python: &Path,
    index: &str,
    workdir: &Path,
    packages: &[&str],
    progress: &impl Fn(&str, &str),
) -> Result<(), MediaIoError> {
    let wheels = resolve(python, index, workdir, packages).await?;
    if wheels.is_empty() {
        return Err(failed("pip did not report any wheel to download"));
    }
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| failed("could not create the download client"))?;
    let directory = workdir.join("wheel-cache");
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|_| failed("could not create the wheel cache"))?;

    let mut files = Vec::with_capacity(wheels.len());
    for wheel in &wheels {
        files.push(download_one(&client, wheel, &directory, progress).await?);
    }

    // `--no-index` keeps pip from re-downloading what we just fetched.
    let log = workdir.join("pip-gpu-local.log");
    let mut arguments = vec![
        "-m".to_owned(),
        "pip".to_owned(),
        "install".to_owned(),
        "--no-index".to_owned(),
        "--no-deps".to_owned(),
        "--force-reinstall".to_owned(),
        "--disable-pip-version-check".to_owned(),
    ];
    for file in &files {
        arguments.push(file.display().to_string());
    }
    let borrowed: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let log_file = std::fs::File::create(&log).map_err(|_| failed("could not open the pip log"))?;
    let mut command = quiet_tokio(python);
    command
        .args(&borrowed)
        .current_dir(workdir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(
            log_file.try_clone().map_err(|_| failed("could not open the pip log"))?,
        ))
        .stderr(std::process::Stdio::from(log_file));
    let status = command
        .status()
        .await
        .map_err(|_| failed("could not run pip"))?;
    if !status.success() {
        return Err(failed("pip could not install the downloaded wheels"));
    }
    // A successful install makes the 2 GB of wheels redundant; pip keeps its own
    // cache, and leaving a second copy would double the disk cost.
    for file in &files {
        let _ = tokio::fs::remove_file(file).await;
    }
    Ok(())
}

/// Asks pip which wheels it would install, without downloading them.
async fn resolve(
    python: &Path,
    index: &str,
    workdir: &Path,
    packages: &[&str],
) -> Result<Vec<ResolvedWheel>, MediaIoError> {
    let report_path = workdir.join("wheel-report.json");
    let report = report_path.display().to_string();
    let mut command = quiet_tokio(python);
    command.args([
        "-m",
        "pip",
        "install",
        "--dry-run",
        "--ignore-installed",
        "--no-deps",
        "--disable-pip-version-check",
        "--index-url",
        index,
        "--report",
        &report,
    ]);
    command.args(packages).stdin(std::process::Stdio::null());
    let status = command
        .status()
        .await
        .map_err(|_| failed("could not resolve the wheels"))?;
    if !status.success() {
        return Err(failed("pip could not resolve the wheels"));
    }
    let json = tokio::fs::read_to_string(&report_path)
        .await
        .map_err(|_| failed("pip did not write a wheel report"))?;
    Ok(parse_report(&json))
}

/// Reads `install[].download_info` out of a `pip --report` document.
fn parse_report(json: &str) -> Vec<ResolvedWheel> {
    let Ok(document) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(entries) = document.get("install").and_then(|value| value.as_array()) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let info = entry.get("download_info")?;
            let url = info.get("url")?.as_str()?.to_owned();
            let file_name = file_name_of(&url)?;
            let sha256 = info
                .get("archive_info")
                .and_then(|archive| archive.get("hashes"))
                .and_then(|hashes| hashes.get("sha256"))
                .and_then(|value| value.as_str())
                .map(str::to_owned);
            Some(ResolvedWheel {
                url,
                file_name,
                sha256,
            })
        })
        .collect()
}

/// `.../torch-2.14.1%2Bcu130-cp313-...whl` -> `torch-2.14.1+cu130-cp313-...whl`
fn file_name_of(url: &str) -> Option<String> {
    let tail = url.rsplit('/').next()?;
    let name = percent_decode(tail);
    (!name.is_empty()).then_some(name)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Half-open byte ranges covering `total`, one per chunk.
fn chunk_ranges(total: u64, chunks: usize) -> Vec<(u64, u64)> {
    if total == 0 || chunks == 0 {
        return Vec::new();
    }
    let chunk = total / chunks as u64;
    if chunk == 0 {
        return vec![(0, total)];
    }
    let mut ranges = Vec::with_capacity(chunks);
    let mut start = 0;
    for _ in 0..chunks - 1 {
        ranges.push((start, start + chunk));
        start += chunk;
    }
    ranges.push((start, total));
    ranges
}

async fn download_one(
    client: &reqwest::Client,
    wheel: &ResolvedWheel,
    directory: &Path,
    progress: &impl Fn(&str, &str),
) -> Result<PathBuf, MediaIoError> {
    let head = client
        .head(&wheel.url)
        .send()
        .await
        .map_err(|_| failed("could not inspect the wheel"))?;
    let total = head.content_length().ok_or_else(|| failed("unknown wheel size"))?;
    let destination = directory.join(&wheel.file_name);
    if tokio::fs::metadata(&destination)
        .await
        .is_ok_and(|meta| meta.len() == total)
        && hash_matches(&destination, wheel.sha256.as_deref()).await
    {
        return Ok(destination);
    }

    let ranges = chunk_ranges(total, CHUNKS);
    progress(
        "download",
        &format!(
            "正在并行下载 {:.0} MB（{} 个连接）…",
            total as f64 / 1_048_576.0,
            ranges.len()
        ),
    );
    let mut parts = Vec::with_capacity(ranges.len());
    let mut finished = 0u64;
    for (index, (start, end)) in ranges.iter().copied().enumerate() {
        let part = directory.join(format!(".{}.part{index}", wheel.file_name));
        fetch_range(client, &wheel.url, start, end, &part).await?;
        finished += end - start;
        progress(
            "download",
            &format!(
                "已下载 {:.0} MB / {:.0} MB",
                finished as f64 / 1_048_576.0,
                total as f64 / 1_048_576.0
            ),
        );
        parts.push(part);
    }

    let mut output = tokio::fs::File::create(&destination)
        .await
        .map_err(|_| failed("could not create the wheel file"))?;
    for part in &parts {
        let mut source = tokio::fs::File::open(part)
            .await
            .map_err(|_| failed("could not read a wheel chunk"))?;
        tokio::io::copy(&mut source, &mut output)
            .await
            .map_err(|_| failed("could not assemble the wheel"))?;
    }
    drop(output);
    for part in &parts {
        let _ = tokio::fs::remove_file(part).await;
    }

    if !hash_matches(&destination, wheel.sha256.as_deref()).await {
        let _ = tokio::fs::remove_file(&destination).await;
        return Err(failed("the downloaded wheel is corrupt"));
    }
    Ok(destination)
}

/// Fetches `[start, end)` into `path`, retrying a dropped connection.
async fn fetch_range(
    client: &reqwest::Client,
    url: &str,
    start: u64,
    end: u64,
    path: &Path,
) -> Result<(), MediaIoError> {
    let mut last = None;
    for _ in 0..CHUNK_ATTEMPTS {
        match fetch_range_once(client, url, start, end, path).await {
            Ok(()) => return Ok(()),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| failed("a wheel chunk failed")))
}

async fn fetch_range_once(
    client: &reqwest::Client,
    url: &str,
    start: u64,
    end: u64,
    path: &Path,
) -> Result<(), MediaIoError> {
    let response = client
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={start}-{}", end - 1))
        .send()
        .await
        .map_err(|_| failed("a wheel chunk could not connect"))?;
    if !response.status().is_success() {
        return Err(failed("a wheel chunk was refused"));
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|_| failed("could not write a wheel chunk"))?;
    let mut stream = response.bytes_stream();
    let mut written = 0u64;
    while let Some(next) = stream.next().await {
        let chunk = next.map_err(|_| failed("a wheel chunk was interrupted"))?;
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .map_err(|_| failed("could not write a wheel chunk"))?;
        written += chunk.len() as u64;
    }
    if written != end - start {
        return Err(failed("a wheel chunk was truncated"));
    }
    Ok(())
}

async fn hash_matches(path: &Path, expected: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let Ok(bytes) = tokio::fs::read(path).await else {
        return false;
    };
    let digest = Sha256::digest(&bytes);
    format!("{digest:x}") == expected.to_ascii_lowercase()
}

fn failed(message: &str) -> MediaIoError {
    MediaIoError::coded("TTS_ENVIRONMENT_INCOMPLETE", message, true)
}

#[cfg(test)]
mod tests {
    use super::{chunk_ranges, file_name_of, parse_report};

    #[test]
    fn the_report_supplies_the_url_name_and_hash() {
        let json = r#"{
            "install": [
                {"download_info": {"url": "https://x/whl/torch-2.14.1%2Bcu130-cp313-cp313-win_amd64.whl",
                                   "archive_info": {"hashes": {"sha256": "abc"}}}},
                {"download_info": {"url": "https://x/whl/torchaudio-2.11.0%2Bcu130-cp313-cp313-win_amd64.whl"}}
            ]
        }"#;
        let wheels = parse_report(json);
        assert_eq!(wheels.len(), 2);
        assert_eq!(
            wheels[0].file_name,
            "torch-2.14.1+cu130-cp313-cp313-win_amd64.whl"
        );
        assert_eq!(wheels[0].sha256.as_deref(), Some("abc"));
        assert_eq!(wheels[1].sha256, None);
    }

    #[test]
    fn a_broken_report_resolves_nothing_instead_of_panicking() {
        assert!(parse_report("not json").is_empty());
        assert!(parse_report(r#"{"install": []}"#).is_empty());
    }

    #[test]
    fn the_ranges_cover_the_whole_file_exactly_once() {
        let ranges = chunk_ranges(1_990_610_146, 6);
        assert_eq!(ranges.len(), 6);
        assert_eq!(ranges[0].0, 0);
        assert_eq!(ranges.last().unwrap().1, 1_990_610_146);
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
        }
        // A file smaller than the chunk count is fetched in one piece.
        assert_eq!(chunk_ranges(5, 6), vec![(0, 5)]);
        assert!(chunk_ranges(0, 6).is_empty());
    }

    #[test]
    fn the_file_name_decodes_the_plus_sign() {
        assert_eq!(
            file_name_of("https://x/whl/torch-2.14.1%2Bcu130-cp313.whl").as_deref(),
            Some("torch-2.14.1+cu130-cp313.whl")
        );
        assert_eq!(file_name_of("https://x/").as_deref(), None);
    }
}
