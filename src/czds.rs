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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthResponse {
    access_token: String,
}

/// Downloads every zone file the account has access to into `out_dir/<tld>.zone.gz`
/// (CZDS serves gzip-compressed zones), `parallel` at a time.
pub async fn download_all(icann: &IcannConfig, out_dir: &Path, parallel: usize) -> Result<ZoneSummary> {
    if icann.username.is_empty() || icann.password.is_empty() {
        bail!("icann.username and icann.password must be set in the config");
    }
    let client = reqwest::Client::builder()
        .user_agent(concat!("whyte/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .build()?;

    let token = client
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

    let links: Vec<String> = client
        .get(LINKS_URL)
        .bearer_auth(&token)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context("fetching zone file links")?
        .json()
        .await
        .context("decoding zone file links")?;
    info!(count = links.len(), "zone files available");

    tokio::fs::create_dir_all(out_dir)
        .await
        .with_context(|| format!("creating {}", out_dir.display()))?;

    let started = Instant::now();
    let total = links.len();
    let mut summary = ZoneSummary { total, ..Default::default() };
    let mut results = futures::stream::iter(links.into_iter().enumerate())
        .map(|(i, url)| {
            let (client, token) = (&client, &token);
            async move {
                let result = match zone_file_name(&url) {
                    Some(name) => {
                        let dest = out_dir.join(&name);
                        download_zone(client, token, &url, &dest).await.map(|bytes| (name, bytes))
                    }
                    None => Err(anyhow::anyhow!("unexpected zone link")),
                };
                (i, url, result)
            }
        })
        .buffer_unordered(parallel.max(1));

    while let Some((i, url, result)) = results.next().await {
        match result {
            Ok((name, bytes)) => {
                summary.succeeded += 1;
                info!("[{}/{total}] {name} {:.2} MB", i + 1, bytes as f64 / 1024.0 / 1024.0);
            }
            Err(err) => {
                summary.failed += 1;
                warn!("[{}/{total}] {url} failed: {err:#}", i + 1);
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

/// `.../downloads/com.zone` -> `com.zone.gz`; rejects anything that is not a plain TLD label.
fn zone_file_name(url: &str) -> Option<String> {
    let tld = url.rsplit('/').next()?.strip_suffix(".zone")?;
    let ok = !tld.is_empty()
        && tld.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    ok.then(|| format!("{}.zone.gz", tld.to_ascii_lowercase()))
}

/// Streams one zone to `<dest>.part`, then renames it into place. Returns the byte count.
async fn download_zone(client: &reqwest::Client, token: &str, url: &str, dest: &Path) -> Result<u64> {
    let resp = client
        .get(url)
        .bearer_auth(token)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_names() {
        assert_eq!(
            zone_file_name("https://czds-api.icann.org/czds/downloads/com.zone").as_deref(),
            Some("com.zone.gz")
        );
        assert_eq!(
            zone_file_name("https://x/czds/downloads/xn--p1ai.zone").as_deref(),
            Some("xn--p1ai.zone.gz")
        );
        assert_eq!(zone_file_name("https://x/czds/downloads/...zone"), None);
        assert_eq!(zone_file_name("https://x/czds/downloads/com"), None);
    }
}
