//! ICANN CZDS zone file download (port of the Go `download_all_zones.go`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

use crate::config::IcannConfig;

const AUTH_URL: &str = "https://account-api.icann.org/api/authenticate";
const LINKS_URL: &str = "https://czds-api.icann.org/czds/downloads/links";
/// Attempts per zone; transient failures (network errors, 429, 5xx) are retried.
const MAX_ATTEMPTS: u32 = 3;
/// Delay before the first retry; doubles on each further retry.
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// A download stalled this long without receiving data fails (and is retried).
const READ_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Default, Clone, Copy)]
pub struct ZoneSummary {
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
}

/// A zone file the account is approved to download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zone {
    pub tld: String,
    pub url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthResponse {
    access_token: String,
}

/// Authenticated CZDS session.
pub struct Client {
    http: reqwest::Client,
    token: String,
    retry_delay: Duration,
}

impl Client {
    pub async fn login(icann: &IcannConfig) -> Result<Self> {
        if icann.username.is_empty() || icann.password.is_empty() {
            bail!("icann.username and icann.password must be set in the config");
        }
        let http = reqwest::Client::builder()
            .user_agent(concat!("whyte/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(READ_TIMEOUT)
            .build()?;
        let token = http
            .post(AUTH_URL)
            .json(&json!({ "username": icann.username, "password": icann.password }))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .context("CZDS authentication failed")?
            .json::<AuthResponse>()
            .await
            .context("decoding CZDS authentication response")?
            .access_token;
        info!("CZDS authentication successful");
        Ok(Self { http, token, retry_delay: RETRY_DELAY })
    }

    /// Zones the account can download, sorted by TLD.
    pub async fn zones(&self) -> Result<Vec<Zone>> {
        let links: Vec<String> = self
            .http
            .get(LINKS_URL)
            .bearer_auth(&self.token)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .context("fetching zone file links")?
            .json()
            .await
            .context("decoding zone file links")?;
        let mut zones: Vec<Zone> = links
            .into_iter()
            .filter_map(|url| match zone_tld(&url) {
                Some(tld) => Some(Zone { tld, url }),
                None => {
                    warn!(%url, "ignoring unexpected zone link");
                    None
                }
            })
            .collect();
        zones.sort_unstable_by(|a, b| a.tld.cmp(&b.tld));
        info!(count = zones.len(), "zone files available");
        Ok(zones)
    }

    /// Downloads `zones` into `out_dir/<tld>.zone.gz` (CZDS serves gzip-compressed zones),
    /// `parallel` at a time.
    pub async fn download(&self, zones: Vec<Zone>, out_dir: &Path, parallel: usize) -> Result<ZoneSummary> {
        tokio::fs::create_dir_all(out_dir)
            .await
            .with_context(|| format!("creating {}", out_dir.display()))?;

        let started = Instant::now();
        let total = zones.len();
        let mut summary = ZoneSummary { total, ..Default::default() };
        let mut results = futures::stream::iter(zones)
            .map(|zone| async move {
                let dest = out_dir.join(format!("{}.zone.gz", zone.tld));
                let result = self.download_zone(&zone, &dest).await;
                (zone, dest, result)
            })
            .buffer_unordered(parallel.max(1));

        let mut done = 0;
        while let Some((zone, dest, result)) = results.next().await {
            done += 1;
            match result {
                Ok(bytes) => {
                    summary.succeeded += 1;
                    info!(
                        "[{done}/{total}] {} {:.2} MB -> {}",
                        zone.tld,
                        bytes as f64 / 1024.0 / 1024.0,
                        dest.display()
                    );
                }
                Err(err) => {
                    summary.failed += 1;
                    warn!("[{done}/{total}] {} failed: {err:#}", zone.tld);
                }
            }
        }
        info!(
            total,
            succeeded = summary.succeeded,
            failed = summary.failed,
            elapsed_s = started.elapsed().as_secs(),
            output = %out_dir.display(),
            "zone download finished"
        );
        Ok(summary)
    }

    /// Downloads one zone, retrying transient failures with exponential backoff.
    async fn download_zone(&self, zone: &Zone, dest: &Path) -> Result<u64> {
        let mut attempt = 1;
        loop {
            match self.try_download_zone(&zone.url, dest).await {
                Err(err) if attempt < MAX_ATTEMPTS && is_transient(&err) => {
                    let delay = self.retry_delay * 2u32.pow(attempt - 1);
                    warn!(
                        "{} attempt {attempt}/{MAX_ATTEMPTS} failed, retrying in {}s: {err:#}",
                        zone.tld,
                        delay.as_secs()
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Streams one zone to `<dest>.part`, then renames it into place. Returns the byte count.
    async fn try_download_zone(&self, url: &str, dest: &Path) -> Result<u64> {
        let resp = self
            .http
            .get(url)
            .bearer_auth(&self.token)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)?;
        let part = PathBuf::from(format!("{}.part", dest.display()));
        let mut file = tokio::fs::File::create(&part).await?;
        let mut body = resp.bytes_stream();
        let mut written = 0u64;
        let result: Result<()> = async {
            while let Some(chunk) = body.next().await {
                let chunk = chunk?;
                file.write_all(&chunk).await?;
                written += chunk.len() as u64;
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        if let Err(err) = result {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(err);
        }
        tokio::fs::rename(&part, dest).await?;
        Ok(written)
    }
}

/// Network-level failures, timeouts, 429 and 5xx are worth retrying; other HTTP statuses
/// (e.g. 403 for an expired approval) and local I/O errors are not.
fn is_transient(err: &anyhow::Error) -> bool {
    match err.downcast_ref::<reqwest::Error>() {
        Some(e) => e
            .status()
            .is_none_or(|s| s.is_server_error() || s == reqwest::StatusCode::TOO_MANY_REQUESTS),
        None => false,
    }
}

/// Keeps only the zones named in `wanted` (case-insensitive); errors on names the account
/// cannot download.
pub fn select(zones: Vec<Zone>, wanted: &[String]) -> Result<Vec<Zone>> {
    let wanted: Vec<String> = wanted
        .iter()
        .map(|t| t.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let missing: Vec<&str> = wanted
        .iter()
        .filter(|t| !zones.iter().any(|z| &z.tld == *t))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        bail!(
            "not available to this account: {} (run `whyte zones --list` to see approved TLDs)",
            missing.join(", ")
        );
    }
    Ok(zones.into_iter().filter(|z| wanted.contains(&z.tld)).collect())
}

/// `.../downloads/com.zone` -> `com`; rejects anything that is not a plain TLD label.
fn zone_tld(url: &str) -> Option<String> {
    let tld = url.rsplit('/').next()?.strip_suffix(".zone")?;
    let ok = !tld.is_empty() && tld.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    ok.then(|| tld.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn zone_tlds() {
        assert_eq!(
            zone_tld("https://czds-api.icann.org/czds/downloads/com.zone").as_deref(),
            Some("com")
        );
        assert_eq!(zone_tld("https://x/czds/downloads/xn--p1ai.zone").as_deref(), Some("xn--p1ai"));
        assert_eq!(zone_tld("https://x/czds/downloads/...zone"), None);
        assert_eq!(zone_tld("https://x/czds/downloads/com"), None);
    }

    #[test]
    fn select_filters_and_reports_missing() {
        let zones = vec![
            Zone { tld: "com".into(), url: "u1".into() },
            Zone { tld: "org".into(), url: "u2".into() },
        ];
        let picked = select(zones.clone(), &[".ORG".into()]).unwrap();
        assert_eq!(picked, vec![Zone { tld: "org".into(), url: "u2".into() }]);

        let err = select(zones, &["org".into(), "xyz".into()]).unwrap_err().to_string();
        assert!(err.contains("xyz") && !err.contains("org,"), "{err}");
    }

    /// Local HTTP server: `/flaky.zone` drops the first connection then serves the zone,
    /// `/denied.zone` always answers 403.
    async fn serve_test_zones() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let flaky = Arc::new(AtomicUsize::new(0));
        let denied = Arc::new(AtomicUsize::new(0));
        let (f, d) = (flaky.clone(), denied.clone());
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp: &[u8] = match req.split_whitespace().nth(1) {
                    Some("/flaky.zone") if f.fetch_add(1, Ordering::SeqCst) == 0 => continue,
                    Some("/flaky.zone") => {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nzone-data"
                    }
                    _ => {
                        d.fetch_add(1, Ordering::SeqCst);
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                };
                sock.write_all(resp).await.unwrap();
            }
        });
        (base, flaky, denied)
    }

    #[tokio::test]
    async fn retries_transient_failures_but_not_client_errors() {
        let (base, flaky, denied) = serve_test_zones().await;
        let client = Client {
            http: reqwest::Client::new(),
            token: "t".into(),
            retry_delay: Duration::from_millis(10),
        };
        let dir = tempfile::tempdir().unwrap();

        let zone = Zone { tld: "flaky".into(), url: format!("{base}/flaky.zone") };
        let dest = dir.path().join("flaky.zone.gz");
        assert_eq!(client.download_zone(&zone, &dest).await.unwrap(), 9);
        assert_eq!(std::fs::read(&dest).unwrap(), b"zone-data");
        assert_eq!(flaky.load(Ordering::SeqCst), 2);

        let zone = Zone { tld: "denied".into(), url: format!("{base}/denied.zone") };
        let dest = dir.path().join("denied.zone.gz");
        let err = client.download_zone(&zone, &dest).await.unwrap_err();
        assert!(err.to_string().contains("403"), "{err:#}");
        assert_eq!(denied.load(Ordering::SeqCst), 1);
        assert!(!dest.exists());
    }
}
