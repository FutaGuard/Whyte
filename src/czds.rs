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
}

impl Client {
    pub async fn login(icann: &IcannConfig) -> Result<Self> {
        if icann.username.is_empty() || icann.password.is_empty() {
            bail!("icann.username and icann.password must be set in the config");
        }
        let http = reqwest::Client::builder()
            .user_agent(concat!("whyte/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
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
        Ok(Self { http, token })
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
        let mut results = futures::stream::iter(zones.into_iter().enumerate())
            .map(|(i, zone)| async move {
                let dest = out_dir.join(format!("{}.zone.gz", zone.tld));
                let result = self.download_zone(&zone.url, &dest).await;
                (i, zone, dest, result)
            })
            .buffer_unordered(parallel.max(1));

        while let Some((i, zone, dest, result)) = results.next().await {
            match result {
                Ok(bytes) => {
                    summary.succeeded += 1;
                    info!(
                        "[{}/{total}] {} {:.2} MB -> {}",
                        i + 1,
                        zone.tld,
                        bytes as f64 / 1024.0 / 1024.0,
                        dest.display()
                    );
                }
                Err(err) => {
                    summary.failed += 1;
                    warn!("[{}/{total}] {} failed: {err:#}", i + 1, zone.tld);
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

    /// Streams one zone to `<dest>.part`, then renames it into place. Returns the byte count.
    async fn download_zone(&self, url: &str, dest: &Path) -> Result<u64> {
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
}
